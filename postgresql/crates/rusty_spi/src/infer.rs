//! Parameter type inference for analyzed queries.
//!
//! The analyzer types `$n` as `unknown`. This pass propagates concrete types
//! from the surrounding expression, from declared parameter OIDs and from
//! `INSERT` target columns so the planner and executor resolve operators for
//! the parameter's real type.

use rusty_planner::query::{
    AggregateExpr, Expr, InsertQuery, InsertSource, JoinTree, Query, SelectQuery, SetOperation,
    TargetEntry,
};
use rusty_types::oid::OID_TEXT;

const OID_UNKNOWN: u32 = 705;

/// Returns `true` when `oid` carries no usable type.
fn is_unknown(oid: u32) -> bool {
    oid == 0 || oid == OID_UNKNOWN
}

/// Declared parameter types, indexed by 1-based parameter number.
struct Context<'a> {
    declared: &'a [u32],
}

impl Context<'_> {
    /// Returns the type known for parameter `number`, if any.
    fn declared_type(&self, number: u32) -> Option<u32> {
        let index = usize::try_from(number).ok()?.checked_sub(1)?;
        self.declared
            .get(index)
            .copied()
            .filter(|oid| !is_unknown(*oid))
    }
}

/// Infers parameter types for `query` and writes them into its `Param` nodes.
pub(crate) fn infer_param_types(query: &mut Query, declared: &[u32]) {
    let context = Context { declared };
    match query {
        Query::Select(select) => infer_select(select, &context),
        Query::Merge(_) => {}
        Query::Insert(insert) => infer_insert(insert, &context),
        Query::Update(update) => {
            for assignment in &mut update.assignments {
                infer_expr(&mut assignment.value, &context);
                hint(&mut assignment.value, assignment.column.type_oid, &context);
            }
            if let Some(predicate) = &mut update.where_clause {
                infer_expr(predicate, &context);
            }
            for target in &mut update.returning {
                infer_expr(&mut target.expr, &context);
            }
        }
        Query::Delete(delete) => {
            if let Some(predicate) = &mut delete.where_clause {
                infer_expr(predicate, &context);
            }
            for target in &mut delete.returning {
                infer_expr(&mut target.expr, &context);
            }
        }
        Query::CreateTable(_) => {}
        _ => {}
    }
}

fn infer_insert(insert: &mut InsertQuery, context: &Context<'_>) {
    match &mut insert.source {
        InsertSource::Values(rows) => {
            for row in rows {
                for (index, expression) in row.iter_mut().enumerate() {
                    infer_expr(expression, context);
                    if let Some(column) = insert.columns.get(index) {
                        hint(expression, column.type_oid, context);
                    }
                }
            }
        }
        InsertSource::Select(select) => infer_select(select, context),
    }
    for target in &mut insert.returning {
        infer_expr(&mut target.expr, context);
    }
}

fn infer_select(select: &mut SelectQuery, context: &Context<'_>) {
    for entry in &mut select.rtable {
        if let Some(subquery) = &mut entry.subquery {
            infer_select(subquery, context);
        }
    }
    infer_join_tree(&mut select.jointree, context);
    for target in &mut select.target_list {
        infer_expr(&mut target.expr, context);
    }
    if let Some(predicate) = &mut select.where_clause {
        infer_expr(predicate, context);
    }
    for expression in &mut select.group_by {
        infer_expr(expression, context);
    }
    if let Some(having) = &mut select.having {
        infer_expr(having, context);
    }
    for clause in &mut select.sort_clause {
        infer_expr(&mut clause.expr, context);
    }
    for expression in &mut select.distinct_on {
        infer_expr(expression, context);
    }
    if let Some(set_op) = &mut select.set_op {
        infer_set_operation(set_op, context);
    }
}

fn infer_set_operation(set_op: &mut SetOperation, context: &Context<'_>) {
    infer_select(&mut set_op.left, context);
    infer_select(&mut set_op.right, context);
    let types: Vec<u32> = set_op
        .target_list
        .iter()
        .map(TargetEntry::type_oid)
        .collect();
    for (index, target) in set_op.left.target_list.iter_mut().enumerate() {
        if let Some(type_oid) = types.get(index) {
            hint(&mut target.expr, *type_oid, context);
        }
    }
    for (index, target) in set_op.right.target_list.iter_mut().enumerate() {
        if let Some(type_oid) = types.get(index) {
            hint(&mut target.expr, *type_oid, context);
        }
    }
}

fn infer_join_tree(tree: &mut JoinTree, context: &Context<'_>) {
    if let JoinTree::Join(join) = tree {
        infer_join_tree(&mut join.left, context);
        infer_join_tree(&mut join.right, context);
        for qual in &mut join.quals {
            infer_expr(qual, context);
        }
    }
}

fn infer_aggregate(aggregate: &mut AggregateExpr, context: &Context<'_>) {
    for argument in &mut aggregate.args {
        infer_expr(argument, context);
    }
    if let Some(filter) = &mut aggregate.filter {
        infer_expr(filter, context);
    }
}

fn infer_expr(expr: &mut Expr, context: &Context<'_>) {
    match expr {
        Expr::Param(param) => {
            if is_unknown(param.param_type) {
                if let Some(type_oid) = context.declared_type(param.number) {
                    param.param_type = type_oid;
                }
            }
        }
        Expr::Op { left, right, .. } => {
            infer_expr(left, context);
            infer_expr(right, context);
            let left_type = left.expr_type();
            let right_type = right.expr_type();
            hint(left, right_type, context);
            hint(right, left_type, context);
        }
        Expr::Unary { expr, .. } => infer_expr(expr, context),
        Expr::Bool { args, .. } => {
            for argument in args {
                infer_expr(argument, context);
            }
        }
        Expr::Not(inner) | Expr::IsNull { expr: inner, .. } | Expr::IsBool { expr: inner, .. } => {
            infer_expr(inner, context);
        }
        Expr::IsDistinctFrom { left, right, .. } => {
            infer_expr(left, context);
            infer_expr(right, context);
            let left_type = left.expr_type();
            let right_type = right.expr_type();
            hint(left, right_type, context);
            hint(right, left_type, context);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            infer_expr(expr, context);
            infer_expr(low, context);
            infer_expr(high, context);
            let type_oid = expr.expr_type();
            hint(low, type_oid, context);
            hint(high, type_oid, context);
            let low_type = low.expr_type();
            hint(expr, low_type, context);
        }
        Expr::InList { expr, list, .. } => {
            infer_expr(expr, context);
            for item in list.iter_mut() {
                infer_expr(item, context);
                hint(item, expr.expr_type(), context);
            }
            let item_type = list.first().map(Expr::expr_type).unwrap_or(0);
            hint(expr, item_type, context);
        }
        Expr::Subscript {
            expr, lower, upper, ..
        } => {
            infer_expr(expr, context);
            if let Some(lower) = lower {
                infer_expr(lower, context);
            }
            if let Some(upper) = upper {
                infer_expr(upper, context);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            infer_expr(expr, context);
            infer_expr(pattern, context);
            if let Some(escape) = escape {
                infer_expr(escape, context);
            }
            hint(expr, OID_TEXT, context);
            hint(pattern, OID_TEXT, context);
        }
        Expr::Cast {
            expr, target_type, ..
        } => {
            infer_expr(expr, context);
            hint(expr, *target_type, context);
        }
        Expr::Func { args, .. } => {
            for argument in args {
                infer_expr(argument, context);
            }
        }
        Expr::Aggregate(aggregate) => infer_aggregate(aggregate, context),
        Expr::Case {
            operand,
            whens,
            else_result,
            result_type,
        } => {
            if let Some(operand) = operand {
                infer_expr(operand, context);
            }
            for (when, then) in whens {
                infer_expr(when, context);
                infer_expr(then, context);
                hint(then, *result_type, context);
            }
            if let Some(else_result) = else_result {
                infer_expr(else_result, context);
                hint(else_result, *result_type, context);
            }
        }
        Expr::Coalesce { args, result_type }
        | Expr::Greatest { args, result_type }
        | Expr::Least { args, result_type } => {
            for argument in args.iter_mut() {
                infer_expr(argument, context);
                hint(argument, *result_type, context);
            }
        }
        Expr::NullIf { left, right, .. } => {
            infer_expr(left, context);
            infer_expr(right, context);
            let left_type = left.expr_type();
            hint(right, left_type, context);
        }
        Expr::Row(items) => {
            for item in items {
                infer_expr(item, context);
            }
        }
        Expr::Composite { fields, .. } => {
            for field in fields {
                infer_expr(field, context);
            }
        }
        Expr::FieldAccess { expr, .. } => {
            infer_expr(expr, context);
        }
        Expr::Array {
            elements,
            element_type,
        } => {
            for element in elements {
                infer_expr(element, context);
                hint(element, *element_type, context);
            }
        }
        Expr::ScalarSubquery(select) | Expr::Exists(select) | Expr::ArraySubquery(select) => {
            infer_select(select, context)
        }
        Expr::InSubquery { expr, subquery, .. } => {
            infer_expr(expr, context);
            infer_select(subquery, context);
            let expr_type = expr.expr_type();
            if let Some(target) = subquery.target_list.first_mut() {
                hint(&mut target.expr, expr_type, context);
            }
            if let Some(target) = subquery.target_list.first() {
                let target_type = target.type_oid();
                hint(expr, target_type, context);
            }
        }
        Expr::AnyAllSubquery { left, subquery, .. } => {
            infer_expr(left, context);
            infer_select(subquery, context);
        }
        Expr::AnyAllArray {
            left,
            array,
            array_type,
            ..
        } => {
            infer_expr(left, context);
            infer_expr(array, context);
            hint(left, *array_type, context);
            hint(array, *array_type, context);
        }
        Expr::WindowFunc(window) => {
            for argument in &mut window.args {
                infer_expr(argument, context);
            }
            if let Some(filter) = &mut window.filter {
                infer_expr(filter, context);
            }
            for expression in &mut window.partition_by {
                infer_expr(expression, context);
            }
            for clause in &mut window.order_by {
                infer_expr(&mut clause.expr, context);
            }
            for bound in [&mut window.frame.start, &mut window.frame.end] {
                if let rusty_planner::query::WindowFrameBound::Preceding(expression)
                | rusty_planner::query::WindowFrameBound::Following(expression) = bound
                {
                    infer_expr(expression, context);
                }
            }
        }
        Expr::Grouping { args, .. } => {
            for argument in args {
                infer_expr(argument, context);
            }
        }
        Expr::JsonFunction {
            context: json_context,
            path,
            on_empty,
            on_error,
            ..
        } => {
            infer_expr(json_context, context);
            infer_expr(path, context);
            for behavior in [on_empty, on_error].into_iter().flatten() {
                if let Some(expr) = &mut behavior.expr {
                    infer_expr(expr, context);
                }
            }
        }
        Expr::JsonRecord { call, .. } => {
            if let Some(base) = &mut call.base {
                infer_expr(base, context);
            }
            infer_expr(&mut call.json, context);
        }
        Expr::Var(_) | Expr::Const(_) | Expr::Default => {}
    }
}

/// Propagates `type_oid` into `expr` when the expression has no type yet.
fn hint(expr: &mut Expr, type_oid: u32, context: &Context<'_>) {
    if is_unknown(type_oid) {
        return;
    }
    match expr {
        Expr::Param(param) => {
            if is_unknown(param.param_type) {
                param.param_type = context.declared_type(param.number).unwrap_or(type_oid);
            }
        }
        Expr::Cast { expr, .. } => hint(expr, type_oid, context),
        _ => {}
    }
}
