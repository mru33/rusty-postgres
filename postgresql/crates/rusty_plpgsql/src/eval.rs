//! Evaluation of SQL expressions inside PL/pgSQL statements.

use std::cmp::Ordering;

use rusty_funcs::Registry;
use rusty_sql::ast::{
    BinaryOp, CaseExpr, Expr, ExprKind, FunctionArg, Literal, TypedLiteral, UnaryOp,
};
use rusty_types::datetime::{Date, Interval, Time, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_INTERVAL, OID_NUMERIC,
    OID_TIMESTAMP,
};

use crate::error::{PlpgsqlError, Result, sqlstate};
use crate::types::{as_i64, as_text_or_empty, compare, func_error, type_oid_for_name};

/// What an expression can resolve names and parameters against.
pub(crate) trait EvalContext {
    /// Resolves a possibly qualified name such as `x` or `rec.field`.
    fn lookup(&self, parts: &[String]) -> Option<Datum>;
    /// Resolves a positional parameter `$n`.
    fn parameter(&self, index: u32) -> Option<Datum>;
    /// The function registry used for operators and calls.
    fn registry(&self) -> &Registry;

    /// Resolves and runs a function that the registry does not provide.
    ///
    /// Returns `None` when no resolver handles the call.
    fn call_function(
        &mut self,
        name: &str,
        args: &[(Option<String>, Datum)],
    ) -> Option<Result<Datum>> {
        let _ = (name, args);
        None
    }

    /// Evaluates a subquery expression such as `(SELECT ...)`.
    ///
    /// Returns `None` when the context cannot run queries.
    fn eval_subquery(&mut self, expr: &Expr) -> Option<Result<Datum>> {
        let _ = expr;
        None
    }
}

/// Evaluates an expression to a single datum.
pub(crate) fn eval(expr: &Expr, context: &mut impl EvalContext) -> Result<Datum> {
    match &expr.kind {
        ExprKind::ColumnRef(reference) => {
            let parts: Vec<String> = reference
                .parts
                .iter()
                .map(|part| part.value.clone())
                .collect();
            context.lookup(&parts).ok_or_else(|| {
                PlpgsqlError::new(
                    sqlstate::UNDEFINED_COLUMN,
                    format!("column \"{}\" does not exist", parts.join(".")),
                )
            })
        }
        ExprKind::Literal(literal) => Ok(literal_datum(literal)),
        ExprKind::Collate { expr: inner, .. } => eval(inner, context),
        ExprKind::Interval(literal) => Ok(literal
            .value
            .parse::<Interval>()
            .map(Datum::Interval)
            .unwrap_or_else(|_| Datum::Text(literal.value.clone()))),
        ExprKind::TypedLiteral(literal) => Ok(typed_literal_datum(literal)),
        ExprKind::CurrentDate => context
            .registry()
            .call("current_date", &[])
            .map_err(func_error),
        ExprKind::CurrentTime(_) => context
            .registry()
            .call("current_time", &[])
            .map_err(func_error),
        ExprKind::CurrentTimestamp(_) => context
            .registry()
            .call("current_timestamp", &[])
            .map_err(func_error),
        ExprKind::LocalTime(_) => context
            .registry()
            .call("localtime", &[])
            .map_err(func_error),
        ExprKind::LocalTimestamp(_) => context
            .registry()
            .call("localtimestamp", &[])
            .map_err(func_error),
        ExprKind::Parameter(index) => context.parameter(*index).ok_or_else(|| {
            PlpgsqlError::new(
                sqlstate::UNDEFINED_COLUMN,
                format!("there is no parameter ${index}"),
            )
        }),
        ExprKind::Unary { op, expr } => {
            let value = eval(expr, context)?;
            unary_op(op.clone(), &value, context.registry())
        }
        ExprKind::Binary { op, left, right } => binary_expr(op, left, right, context),
        ExprKind::IsNull { expr, negated } => {
            let value = eval(expr, context)?;
            Ok(Datum::Bool(value.is_null() != *negated))
        }
        ExprKind::IsBool {
            expr,
            value,
            negated,
        } => {
            let evaluated = eval(expr, context)?;
            let actual = match evaluated {
                Datum::Bool(flag) => Some(flag),
                Datum::Null => None,
                other => {
                    return Err(PlpgsqlError::new(
                        sqlstate::DATATYPE_MISMATCH,
                        format!(
                            "argument of IS TRUE must be type boolean, not type {}",
                            other.type_name()
                        ),
                    ));
                }
            };
            let matches = actual == *value;
            Ok(Datum::Bool(if *negated { !matches } else { matches }))
        }
        ExprKind::IsJson {
            expr,
            negated,
            item_type,
            unique_keys,
        } => {
            let value = eval(expr, context)?;
            let item_type = match item_type {
                None | Some(rusty_sql::ast::JsonItemType::Value) => "value",
                Some(rusty_sql::ast::JsonItemType::Array) => "array",
                Some(rusty_sql::ast::JsonItemType::Object) => "object",
                Some(rusty_sql::ast::JsonItemType::Scalar) => "scalar",
            };
            let datum = context
                .registry()
                .call(
                    "pg_is_json",
                    &[
                        value,
                        Datum::Text(item_type.to_owned()),
                        Datum::Bool(*unique_keys),
                    ],
                )
                .map_err(func_error)?;
            Ok(match datum {
                Datum::Null => Datum::Null,
                Datum::Bool(flag) => Datum::Bool(flag != *negated),
                other => other,
            })
        }
        ExprKind::IsDistinctFrom {
            left,
            right,
            negated,
        } => {
            let left = eval(left, context)?;
            let right = eval(right, context)?;
            let equal = match (&left, &right) {
                (Datum::Null, Datum::Null) => true,
                (Datum::Null, _) | (_, Datum::Null) => false,
                _ => matches!(
                    context
                        .registry()
                        .call("eq", &[left, right])
                        .map_err(func_error)?,
                    Datum::Bool(true)
                ),
            };
            Ok(Datum::Bool(equal == *negated))
        }
        ExprKind::Between {
            expr,
            low,
            high,
            negated,
            ..
        } => {
            let value = eval(expr, context)?;
            let low = eval(low, context)?;
            let high = eval(high, context)?;
            let lower =
                compare(context.registry(), &value, &low)?.map(|order| order != Ordering::Less);
            let upper =
                compare(context.registry(), &value, &high)?.map(|order| order != Ordering::Greater);
            let result = three_and(lower, upper).map(|inside| inside != *negated);
            Ok(option_bool(result))
        }
        ExprKind::InList {
            expr,
            list,
            negated,
        } => {
            let value = eval(expr, context)?;
            let mut saw_null = false;
            for item in list {
                let candidate = eval(item, context)?;
                match compare(context.registry(), &value, &candidate)? {
                    Some(Ordering::Equal) => return Ok(Datum::Bool(!*negated)),
                    None => saw_null = true,
                    Some(_) => {}
                }
            }
            if saw_null {
                Ok(Datum::Null)
            } else {
                Ok(Datum::Bool(*negated))
            }
        }
        ExprKind::Like {
            expr,
            pattern,
            escape,
            case_insensitive,
            similar,
            negated,
        } => {
            if *similar {
                let value = eval(expr, context)?;
                let pattern_value = eval(pattern, context)?;
                if value.is_null() || pattern_value.is_null() {
                    return Ok(Datum::Null);
                }
                let escape_value = match escape {
                    Some(escape) => eval(escape, context)?,
                    None => Datum::Text("\\".into()),
                };
                let name = if escape.is_some() {
                    "similar_to_escape"
                } else {
                    "similar_to"
                };
                let mut args = vec![value, pattern_value];
                if escape.is_some() {
                    args.push(escape_value);
                }
                let result = context.registry().call(name, &args).map_err(func_error)?;
                return Ok(match result {
                    Datum::Bool(matched) => Datum::Bool(matched != *negated),
                    other => other,
                });
            }
            let value = eval(expr, context)?;
            let pattern_value = eval(pattern, context)?;
            if value.is_null() || pattern_value.is_null() {
                return Ok(Datum::Null);
            }
            let escape_char = match escape {
                Some(escape) => {
                    let escape = eval(escape, context)?;
                    as_text_or_empty(&escape).chars().next()
                }
                None => None,
            };
            let matched = like_match(
                &as_text_or_empty(&value),
                &as_text_or_empty(&pattern_value),
                *case_insensitive,
                escape_char,
            );
            Ok(Datum::Bool(matched != *negated))
        }
        ExprKind::Case(case) => eval_case(case, context),
        ExprKind::Cast { expr, type_name } => {
            let value = eval(expr, context)?;
            let target = type_oid_for_name(&type_name.words.join(" "));
            crate::types::coerce(&value, target)
        }
        ExprKind::Coalesce(items) => {
            for item in items {
                let value = eval(item, context)?;
                if !value.is_null() {
                    return Ok(value);
                }
            }
            Ok(Datum::Null)
        }
        ExprKind::NullIf { left, right } => {
            let left = eval(left, context)?;
            let right = eval(right, context)?;
            let equal = match (&left, &right) {
                (Datum::Null, _) | (_, Datum::Null) => false,
                _ => matches!(
                    context
                        .registry()
                        .call("eq", &[left.clone(), right])
                        .map_err(func_error)?,
                    Datum::Bool(true)
                ),
            };
            if equal { Ok(Datum::Null) } else { Ok(left) }
        }
        ExprKind::Greatest(items) | ExprKind::Least(items) => {
            let greatest = matches!(expr.kind, ExprKind::Greatest(_));
            let mut best: Option<Datum> = None;
            for item in items {
                let value = eval(item, context)?;
                if value.is_null() {
                    continue;
                }
                best = Some(match best {
                    None => value,
                    Some(current) => {
                        let order = compare(context.registry(), &value, &current)?
                            .unwrap_or(Ordering::Equal);
                        let take = if greatest {
                            order == Ordering::Greater
                        } else {
                            order == Ordering::Less
                        };
                        if take { value } else { current }
                    }
                });
            }
            Ok(best.unwrap_or(Datum::Null))
        }
        ExprKind::Function(call) => {
            let name = call
                .name
                .last()
                .map(|ident| ident.value.clone())
                .unwrap_or_default();
            let qualified = call
                .name
                .parts
                .iter()
                .map(|part| part.value.as_str())
                .collect::<Vec<_>>()
                .join(".");
            if call.star {
                return Err(unsupported());
            }
            let resolved_args = if call.args.iter().any(|arg| {
                matches!(arg, FunctionArg::Named { .. })
            }) {
                match rusty_funcs::function_arg_names(&name) {
                    Some(names) => match rusty_sql::ast::resolve_function_arguments(&call.args, names)
                    {
                        Ok(Some(args)) => Some(args),
                        Ok(None) => None,
                        Err(rusty_sql::ast::FunctionArgError::DuplicateName(argument)) => {
                            return Err(PlpgsqlError::new(
                                sqlstate::SYNTAX_ERROR,
                                format!("argument name \"{argument}\" used more than once"),
                            ));
                        }
                        Err(rusty_sql::ast::FunctionArgError::PositionalAfterNamed) => {
                            return Err(PlpgsqlError::new(
                                sqlstate::SYNTAX_ERROR,
                                "positional argument cannot follow named argument",
                            ));
                        }
                        Err(_) => {
                            return Err(PlpgsqlError::new(
                                sqlstate::UNDEFINED_FUNCTION,
                                format!("function {name}(...) does not exist"),
                            ));
                        }
                    },
                    None => None,
                }
            } else {
                None
            };
            let args = eval_call_arguments(resolved_args.as_deref().unwrap_or(&call.args), context)?;
            let values: Vec<Datum> = args.iter().map(|(_, value)| value.clone()).collect();
            if args.iter().all(|(name, _)| name.is_none()) {
                let outcome = context.registry().call(&name, &values);
                match outcome {
                    Ok(value) => Ok(value),
                    Err(rusty_funcs::FuncError::UndefinedFunction { .. }) => {
                        match context.call_function(&qualified, &args) {
                            Some(result) => result,
                            None => Err(undefined_function_error(&name, &values)),
                        }
                    }
                    Err(error) => Err(func_error(error)),
                }
            } else {
                match context.call_function(&qualified, &args) {
                    Some(result) => result,
                    None => Err(undefined_function_error(&name, &values)),
                }
            }
        }
        ExprKind::Nested(inner) => eval(inner, context),
        ExprKind::Array(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(eval(item, context)?);
            }
            Ok(Datum::Array(values))
        }
        ExprKind::Row(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(eval(item, context)?);
            }
            Ok(Datum::Array(values))
        }
        ExprKind::Subscript {
            expr,
            lower,
            upper,
            is_slice,
        } => {
            let value = eval(expr, context)?;
            let lower = match lower {
                Some(lower) => as_i64(&eval(lower, context)?)?,
                None => 1,
            };
            let upper = match upper {
                Some(upper) => Some(as_i64(&eval(upper, context)?)?),
                None => None,
            };
            match value {
                Datum::Array(items) => {
                    if *is_slice || upper.is_some() {
                        let start = usize::try_from(lower.max(1) - 1).unwrap_or(usize::MAX);
                        let end =
                            usize::try_from(upper.unwrap_or(lower).max(0)).unwrap_or(usize::MAX);
                        Ok(Datum::Array(
                            items
                                .get(start..end.min(items.len()))
                                .unwrap_or(&[])
                                .to_vec(),
                        ))
                    } else {
                        let index = usize::try_from(lower).unwrap_or(usize::MAX);
                        Ok(items
                            .get(index.saturating_sub(1))
                            .cloned()
                            .unwrap_or(Datum::Null))
                    }
                }
                other => Err(PlpgsqlError::new(
                    sqlstate::DATATYPE_MISMATCH,
                    format!("cannot subscript type {}", other.type_name()),
                )),
            }
        }
        ExprKind::AnyAll(_)
        | ExprKind::Exists(_)
        | ExprKind::Subquery(_)
        | ExprKind::InSubquery { .. } => match context.eval_subquery(expr) {
            Some(result) => result,
            None => Err(unsupported()),
        },
        ExprKind::ArraySubquery(_)
        | ExprKind::FieldAccess { .. }
        | ExprKind::Default
        | ExprKind::JsonFunction(_)
        | ExprKind::Grouping(_)
        | ExprKind::Error
        | ExprKind::JsonTable(_) => Err(unsupported()),
    }
}

/// Evaluates the arguments of a function call, keeping named-argument labels.
pub(crate) fn eval_call_arguments(
    args: &[FunctionArg],
    context: &mut impl EvalContext,
) -> Result<Vec<(Option<String>, Datum)>> {
    let mut evaluated = Vec::with_capacity(args.len());
    let mut named_seen = false;
    for arg in args {
        match arg {
            FunctionArg::Named { name, value } => {
                named_seen = true;
                evaluated.push((Some(name.value.clone()), eval(value, context)?));
            }
            FunctionArg::Expr(expr) => {
                if let Some((name, inner)) = named_argument(expr) {
                    named_seen = true;
                    evaluated.push((Some(name), eval(inner, context)?));
                } else {
                    if named_seen {
                        return Err(PlpgsqlError::new(
                            sqlstate::SYNTAX_ERROR,
                            "positional argument cannot follow named argument",
                        ));
                    }
                    evaluated.push((None, eval(expr, context)?));
                }
            }
        }
    }
    Ok(evaluated)
}

/// Recognizes `name => value` as a named argument.
fn named_argument(expr: &Expr) -> Option<(String, &Expr)> {
    let ExprKind::Binary {
        op: BinaryOp::Other(operator),
        left,
        right,
    } = &expr.kind
    else {
        return None;
    };
    if operator != "=>" {
        return None;
    }
    let ExprKind::ColumnRef(reference) = &left.kind else {
        return None;
    };
    if reference.parts.len() != 1 {
        return None;
    }
    Some((reference.parts[0].value.clone(), right))
}

/// Evaluates a `CASE` expression.
fn eval_case(case: &CaseExpr, context: &mut impl EvalContext) -> Result<Datum> {
    let operand = match &case.operand {
        Some(operand) => Some(eval(operand, context)?),
        None => None,
    };
    for when in &case.whens {
        let condition = eval(&when.condition, context)?;
        let matched = match &operand {
            Some(value) => {
                if value.is_null() || condition.is_null() {
                    false
                } else {
                    matches!(
                        context
                            .registry()
                            .call("eq", &[value.clone(), condition])
                            .map_err(func_error)?,
                        Datum::Bool(true)
                    )
                }
            }
            None => matches!(condition, Datum::Bool(true)),
        };
        if matched {
            return eval(&when.result, context);
        }
    }
    match &case.else_result {
        Some(result) => eval(result, context),
        None => Err(PlpgsqlError::new(
            sqlstate::CASE_NOT_FOUND,
            "case not found",
        )),
    }
}

/// Evaluates a binary expression, short-circuiting boolean operators.
fn binary_expr(
    op: &BinaryOp,
    left: &Expr,
    right: &Expr,
    context: &mut impl EvalContext,
) -> Result<Datum> {
    match op {
        BinaryOp::And => {
            let left = crate::types::as_bool(&eval(left, context)?)?;
            if left == Some(false) {
                return Ok(Datum::Bool(false));
            }
            let right = crate::types::as_bool(&eval(right, context)?)?;
            return Ok(option_bool(three_and(left, right)));
        }
        BinaryOp::Or => {
            let left = crate::types::as_bool(&eval(left, context)?)?;
            if left == Some(true) {
                return Ok(Datum::Bool(true));
            }
            let right = crate::types::as_bool(&eval(right, context)?)?;
            return Ok(option_bool(three_or(left, right)));
        }
        _ => {}
    }
    let left = eval(left, context)?;
    let right = eval(right, context)?;
    let registry = context.registry();
    match op {
        BinaryOp::Eq
        | BinaryOp::NotEq
        | BinaryOp::Lt
        | BinaryOp::LtEq
        | BinaryOp::Gt
        | BinaryOp::GtEq => {
            let name = match op {
                BinaryOp::Eq => "eq",
                BinaryOp::NotEq => "ne",
                BinaryOp::Lt => "lt",
                BinaryOp::LtEq => "le",
                BinaryOp::Gt => "gt",
                _ => "ge",
            };
            registry.call(name, &[left, right]).map_err(func_error)
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
            let name = arithmetic_name(op, &left, &right);
            registry.call(&name, &[left, right]).map_err(func_error)
        }
        BinaryOp::Exp => {
            let base = as_f64(&left)?;
            let exponent = as_f64(&right)?;
            Ok(Datum::Float8(base.powf(exponent)))
        }
        BinaryOp::Like
        | BinaryOp::NotLike
        | BinaryOp::ILike
        | BinaryOp::NotILike
        | BinaryOp::SimilarTo
        | BinaryOp::NotSimilarTo => {
            if left.is_null() || right.is_null() {
                return Ok(Datum::Null);
            }
            if let Some(name) = match op {
                BinaryOp::SimilarTo => Some("similar_to"),
                BinaryOp::NotSimilarTo => Some("notsimilar_to"),
                _ => None,
            } {
                return registry.call(name, &[left, right]).map_err(func_error);
            }
            let matched = like_match(
                &as_text_or_empty(&left),
                &as_text_or_empty(&right),
                matches!(op, BinaryOp::ILike | BinaryOp::NotILike),
                None,
            );
            let negated = matches!(op, BinaryOp::NotLike | BinaryOp::NotILike);
            Ok(Datum::Bool(matched != negated))
        }
        BinaryOp::Other(operator) if operator == "||" => {
            if left.is_null() || right.is_null() {
                Ok(Datum::Null)
            } else {
                Ok(Datum::Text(format!("{left}{right}")))
            }
        }
        BinaryOp::Other(operator) => Err(PlpgsqlError::new(
            sqlstate::FEATURE_NOT_SUPPORTED,
            format!("operator {operator} is not supported in PL/pgSQL expressions"),
        )),
        BinaryOp::And | BinaryOp::Or => unreachable!("boolean operators are handled above"),
    }
}

/// Evaluates a unary operator.
fn unary_op(op: UnaryOp, value: &Datum, registry: &Registry) -> Result<Datum> {
    match op {
        UnaryOp::Plus => Ok(value.clone()),
        UnaryOp::Minus => {
            let name = match value.type_oid() {
                OID_INT2 => "int2um",
                OID_INT4 => "int4um",
                OID_INT8 => "int8um",
                OID_FLOAT4 => "float4um",
                OID_FLOAT8 => "float8um",
                OID_NUMERIC => "numeric_uminus",
                _ => "int4um",
            };
            registry
                .call(name, std::slice::from_ref(value))
                .map_err(func_error)
        }
        UnaryOp::Not => registry
            .call("not", std::slice::from_ref(value))
            .map_err(func_error),
        UnaryOp::Other(op) => Err(PlpgsqlError::new(
            sqlstate::FEATURE_NOT_SUPPORTED,
            format!("prefix operator {op} is not supported"),
        )),
    }
}

/// Chooses the registry function implementing an arithmetic operator.
fn arithmetic_name(op: &BinaryOp, left: &Datum, right: &Datum) -> String {
    match (op, left.type_oid(), right.type_oid()) {
        (BinaryOp::Add, OID_DATE, OID_INT4) => return "date_pli".to_owned(),
        (BinaryOp::Sub, OID_DATE, OID_INT4) => return "date_mii".to_owned(),
        (BinaryOp::Sub, OID_DATE, OID_DATE) => return "date_mi".to_owned(),
        (BinaryOp::Add, OID_TIMESTAMP, OID_INTERVAL) => return "timestamp_pl_interval".to_owned(),
        (BinaryOp::Sub, OID_TIMESTAMP, OID_INTERVAL) => return "timestamp_mi_interval".to_owned(),
        (BinaryOp::Sub, OID_TIMESTAMP, OID_TIMESTAMP) => return "timestamp_mi".to_owned(),
        _ => {}
    }
    let family = wider_type(left.type_oid(), right.type_oid());
    let suffix = match op {
        BinaryOp::Add => "pl",
        BinaryOp::Sub => "mi",
        BinaryOp::Mul => "mul",
        BinaryOp::Div => "div",
        _ => "mod",
    };
    match family {
        OID_INT2 => format!("int2{suffix}"),
        OID_INT4 => format!("int4{suffix}"),
        OID_INT8 => format!("int8{suffix}"),
        OID_FLOAT4 => format!("float4{suffix}"),
        OID_FLOAT8 => format!("float8{suffix}"),
        OID_NUMERIC => match op {
            BinaryOp::Add => "numeric_add".to_owned(),
            BinaryOp::Sub => "numeric_sub".to_owned(),
            BinaryOp::Mul => "numeric_mul".to_owned(),
            BinaryOp::Div => "numeric_div".to_owned(),
            _ => "numeric_mod".to_owned(),
        },
        _ => format!("int4{suffix}"),
    }
}

/// Picks the wider of two numeric type OIDs.
fn wider_type(left: u32, right: u32) -> u32 {
    fn rank(oid: u32) -> u8 {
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
    if rank(left) >= rank(right) {
        left
    } else {
        right
    }
}

/// Converts a literal node to a datum.
fn literal_datum(literal: &Literal) -> Datum {
    match literal {
        Literal::String(text) => Datum::Text(text.clone()),
        Literal::Number(text) => number_datum(text),
        Literal::Boolean(flag) => Datum::Bool(*flag),
        Literal::Null => Datum::Null,
        Literal::BitString(bits) => Datum::Text(bits.clone()),
        Literal::HexString(hex) => match hex_decode(hex) {
            Some(bytes) => Datum::Bytea(bytes),
            None => Datum::Text(hex.clone()),
        },
    }
}

/// Converts a typed literal such as `DATE '2024-01-01'` to a datum.
fn typed_literal_datum(literal: &TypedLiteral) -> Datum {
    let type_name = literal.type_name.words.join(" ");
    let value = literal.value.as_str();
    let parsed = match type_name.as_str() {
        "date" => value.parse::<Date>().map(Datum::Date),
        "time" | "time without time zone" => value.parse::<Time>().map(Datum::Time),
        "timestamp" | "timestamp without time zone" => {
            value.parse::<Timestamp>().map(Datum::Timestamp)
        }
        "timestamp with time zone" | "timestamptz" => {
            value.parse::<TimestampTz>().map(Datum::TimestampTz)
        }
        "interval" => value.parse::<Interval>().map(Datum::Interval),
        _ => return Datum::Text(literal.value.clone()),
    };
    parsed.unwrap_or_else(|_| Datum::Text(literal.value.clone()))
}

/// Decodes a hexadecimal string into bytes.
fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    text.as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16)?;
            let low = (pair[1] as char).to_digit(16)?;
            Some((high * 16 + low) as u8)
        })
        .collect()
}

/// Parses a numeric literal, preferring integers.
fn number_datum(text: &str) -> Datum {
    if text.contains('.') || text.contains('e') || text.contains('E') {
        return Numeric::parse(text)
            .map(Datum::Numeric)
            .unwrap_or_else(|_| Datum::Text(text.to_owned()));
    }
    if let Ok(value) = text.parse::<i32>() {
        Datum::Int4(value)
    } else if let Ok(value) = text.parse::<i64>() {
        Datum::Int8(value)
    } else {
        Numeric::parse(text)
            .map(Datum::Numeric)
            .unwrap_or_else(|_| Datum::Text(text.to_owned()))
    }
}

/// Converts a datum to `f64` for the exponent operator.
fn as_f64(value: &Datum) -> Result<f64> {
    match value {
        Datum::Int2(number) => Ok(f64::from(*number)),
        Datum::Int4(number) => Ok(f64::from(*number)),
        Datum::Int8(number) => Ok(*number as f64),
        Datum::Float4(number) => Ok(f64::from(*number)),
        Datum::Float8(number) => Ok(*number),
        Datum::Numeric(number) => Ok(number.to_string().parse().unwrap_or(f64::NAN)),
        Datum::Null => Ok(f64::NAN),
        other => Err(PlpgsqlError::new(
            sqlstate::DATATYPE_MISMATCH,
            format!("operator ^ is not defined for type {}", other.type_name()),
        )),
    }
}

/// SQL three-valued `AND`.
fn three_and(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    match (left, right) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

/// SQL three-valued `OR`.
fn three_or(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    match (left, right) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

/// Turns an optional boolean into a datum.
fn option_bool(value: Option<bool>) -> Datum {
    value.map_or(Datum::Null, Datum::Bool)
}

/// Returns the error for an expression form the evaluator does not handle.
fn unsupported() -> PlpgsqlError {
    PlpgsqlError::new(
        sqlstate::FEATURE_NOT_SUPPORTED,
        "this expression form is not supported in PL/pgSQL",
    )
}

/// Returns the `42883` error for a function call with no matching signature.
fn undefined_function_error(name: &str, args: &[Datum]) -> PlpgsqlError {
    let types: Vec<&str> = args.iter().map(Datum::type_name).collect();
    PlpgsqlError::new(
        sqlstate::UNDEFINED_FUNCTION,
        format!("function {name}({}) does not exist", types.join(", ")),
    )
}

/// Matches `text` against a SQL `LIKE` pattern.
pub(crate) fn like_match(
    text: &str,
    pattern: &str,
    case_insensitive: bool,
    escape: Option<char>,
) -> bool {
    #[derive(Clone, Copy)]
    enum Piece {
        Any,
        One,
        Literal(char),
    }

    let fold = |value: &str| -> Vec<char> {
        if case_insensitive {
            value.to_lowercase().chars().collect()
        } else {
            value.chars().collect()
        }
    };
    let text = fold(text);
    let pattern = fold(pattern);

    let mut pieces = Vec::with_capacity(pattern.len());
    let mut chars = pattern.iter().copied();
    while let Some(character) = chars.next() {
        if Some(character) == escape {
            pieces.push(Piece::Literal(chars.next().unwrap_or(character)));
            continue;
        }
        match character {
            '%' => pieces.push(Piece::Any),
            '_' => pieces.push(Piece::One),
            other => pieces.push(Piece::Literal(other)),
        }
    }

    let mut dp = vec![false; text.len() + 1];
    dp[0] = true;
    for piece in pieces {
        let mut next = vec![false; text.len() + 1];
        match piece {
            Piece::Any => {
                let mut seen = false;
                for index in 0..=text.len() {
                    seen = seen || dp[index];
                    next[index] = seen;
                }
            }
            Piece::One => {
                if !text.is_empty() {
                    next[1..=text.len()].copy_from_slice(&dp[..text.len()]);
                }
            }
            Piece::Literal(expected) => {
                for index in 1..=text.len() {
                    next[index] = dp[index - 1] && text[index - 1] == expected;
                }
            }
        }
        dp = next;
    }
    dp[text.len()]
}
