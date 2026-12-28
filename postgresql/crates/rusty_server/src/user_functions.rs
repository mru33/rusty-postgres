//! Expansion of user-defined SQL function calls in parsed statements.
//!
//! The planner only knows the built-in function registry, so calls to
//! functions created with `CREATE FUNCTION` are replaced by their body before
//! planning. A SQL function body is parsed as a query (wrapping bare
//! expressions in `SELECT`), parameter references are replaced with the call
//! arguments, and the result is either inlined as a single expression or kept
//! as a scalar subquery.

use std::collections::BTreeMap;

use rusty_catalog::Catalog;
use rusty_sql::ast::{
    Expr, ExprKind, FromItem, FromRelation, FunctionArg, FunctionCall, GroupByItem,
    GroupByItemKind, InsertSource, JoinConstraint, MergeAction, ObjectName, SelectBody,
    SelectItem, SelectItemKind, SelectStmt, Statement, TypeName, WithClause, WindowRef,
    WindowSpec,
};
use rusty_sql::Span;
use rusty_types::oid;

use crate::ddl::FunctionMeta;
use crate::error::{DbError, sqlstate};

/// Maximum nesting depth of expanded SQL function calls.
const MAX_FUNCTION_DEPTH: usize = 32;

/// Replaces calls to user-defined functions in `statement` with their bodies.
pub(crate) fn expand_statement(
    functions: &BTreeMap<u32, FunctionMeta>,
    catalog: &Catalog,
    statement: &mut Statement,
) -> Result<(), DbError> {
    let expander = Expander { functions, catalog };
    walk_statement_mut(statement, &mut |expr| expander.expand_node(expr, 0))
}

/// Returns whether `statement` calls a user-defined function.
pub(crate) fn statement_uses_function(
    functions: &BTreeMap<u32, FunctionMeta>,
    catalog: &Catalog,
    statement: &Statement,
) -> bool {
    let mut probe = statement.clone();
    let expander = Expander { functions, catalog };
    let mut found = false;
    let _ = walk_statement_mut(&mut probe, &mut |expr| {
        if let ExprKind::Function(call) = &expr.kind
            && expander.lookup(&call.name, call.args.len()).is_some()
        {
            found = true;
        }
        Ok(())
    });
    found
}

struct Expander<'a> {
    functions: &'a BTreeMap<u32, FunctionMeta>,
    catalog: &'a Catalog,
}

impl Expander<'_> {
    fn expand_node(&self, expr: &mut Expr, depth: usize) -> Result<(), DbError> {
        let ExprKind::Function(call) = &expr.kind else {
            return Ok(());
        };
        let Some(meta) = self.lookup(&call.name, call.args.len()) else {
            return Ok(());
        };
        if depth >= MAX_FUNCTION_DEPTH {
            return Err(DbError::new("54001", "stack depth limit exceeded"));
        }
        let call = call.clone();
        let replacement = self.expand_call(&call, &meta, depth)?;
        expr.kind = replacement;
        Ok(())
    }

    fn lookup(&self, name: &ObjectName, arg_count: usize) -> Option<FunctionMeta> {
        let function_name = name.parts.last()?.value.as_str();
        let schema = if name.parts.len() >= 2 {
            Some(name.parts[name.parts.len() - 2].value.as_str())
        } else {
            None
        };
        let mut found: Option<FunctionMeta> = None;
        for meta in self.functions.values() {
            if meta.is_procedure || meta.entry.name != function_name {
                continue;
            }
            if meta.entry.arg_types.len() != arg_count {
                continue;
            }
            if let Some(schema) = schema {
                let Ok(namespace) = self.catalog.namespace_by_oid(meta.entry.namespace) else {
                    continue;
                };
                if namespace.name != schema {
                    continue;
                }
            }
            let replace = match &found {
                Some(existing) => meta.entry.oid.value() < existing.entry.oid.value(),
                None => true,
            };
            if replace {
                found = Some(meta.clone());
            }
        }
        found
    }

    fn expand_call(
        &self,
        call: &FunctionCall,
        meta: &FunctionMeta,
        depth: usize,
    ) -> Result<ExprKind, DbError> {
        if meta.language.eq_ignore_ascii_case("plpgsql") {
            return Err(DbError::feature_not_supported(
                "PL/pgSQL functions",
            ));
        }
        if !meta.language.eq_ignore_ascii_case("sql") {
            return Err(DbError::feature_not_supported(&format!(
                "functions in language \"{}\"",
                meta.language
            )));
        }
        let body = meta.body.as_deref().unwrap_or(&meta.entry.source);
        let mut select = parse_sql_function_body(body)?;
        let args: Vec<Expr> = call
            .args
            .iter()
            .map(|FunctionArg::Expr(argument)| argument.clone())
            .collect();
        substitute_parameters(&mut select, meta, &args)?;
        let kind = if let Some(mut expression) = simple_select_expression(&select) {
            self.expand_expression(&mut expression, depth + 1)?;
            expression.kind
        } else {
            expand_select(&mut select, self, depth + 1)?;
            ExprKind::Subquery(Box::new(select))
        };
        Ok(cast_result(kind, call.span, meta))
    }

    fn expand_expression(&self, expr: &mut Expr, depth: usize) -> Result<(), DbError> {
        walk_expr_mut(expr, &mut |node| self.expand_node(node, depth))
    }
}

fn expand_select(select: &mut SelectStmt, expander: &Expander<'_>, depth: usize) -> Result<(), DbError> {
    walk_select_mut(select, &mut |node| expander.expand_node(node, depth))
}

fn cast_result(kind: ExprKind, span: Span, meta: &FunctionMeta) -> ExprKind {
    let return_oid = meta.entry.return_type.value();
    if return_oid == oid::OID_VOID {
        return kind;
    }
    let name = rusty_funcs::type_name(return_oid);
    if name == "unknown" {
        return kind;
    }
    let words: Vec<String> = name.split_whitespace().map(str::to_owned).collect();
    if words.is_empty() {
        return kind;
    }
    ExprKind::Cast {
        expr: Box::new(Expr { kind, span }),
        type_name: TypeName {
            words,
            modifiers: Vec::new(),
            array_dims: Vec::new(),
            span,
        },
    }
}

fn parse_sql_function_body(body: &str) -> Result<SelectStmt, DbError> {
    let trimmed = body.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() {
        return Err(DbError::new(
            sqlstate::SYNTAX_ERROR,
            "SQL function body is empty",
        ));
    }
    let first = trimmed.split_whitespace().next().unwrap_or("");
    let starts_query = first.eq_ignore_ascii_case("select")
        || first.eq_ignore_ascii_case("with")
        || first.eq_ignore_ascii_case("values")
        || trimmed.starts_with('(');
    let sql = if starts_query {
        trimmed.to_owned()
    } else {
        format!("SELECT {trimmed}")
    };
    let statements = rusty_sql::parse_sql(&sql).map_err(|error| {
        DbError::new(
            sqlstate::SYNTAX_ERROR,
            format!("{} at or near \"{}\"", error.message, error.near),
        )
    })?;
    let mut found = None;
    for statement in statements {
        if matches!(statement, Statement::Empty(_)) {
            continue;
        }
        if found.is_some() {
            return Err(DbError::feature_not_supported(
                "multiple statements in a SQL function body",
            ));
        }
        found = Some(statement);
    }
    match found {
        Some(Statement::Select(select)) => Ok(select),
        Some(_) => Err(DbError::feature_not_supported(
            "SQL function body must be a SELECT",
        )),
        None => Err(DbError::new(
            sqlstate::SYNTAX_ERROR,
            "SQL function body is empty",
        )),
    }
}

fn simple_select_expression(select: &SelectStmt) -> Option<Expr> {
    if select.with.is_some()
        || !select.order_by.is_empty()
        || select.limit.is_some()
        || select.offset.is_some()
        || select.fetch.is_some()
        || !select.locking.is_empty()
    {
        return None;
    }
    let SelectBody::Simple(simple) = &select.body else {
        return None;
    };
    if simple.distinct.is_some()
        || simple.into.is_some()
        || !simple.from.is_empty()
        || simple.selection.is_some()
        || !simple.group_by.is_empty()
        || simple.having.is_some()
        || !simple.window.is_empty()
        || simple.targets.len() != 1
    {
        return None;
    }
    match &simple.targets[0].kind {
        SelectItemKind::Expr(expr) => Some(expr.clone()),
        SelectItemKind::Wildcard { .. } => None,
    }
}

fn substitute_parameters(
    select: &mut SelectStmt,
    meta: &FunctionMeta,
    args: &[Expr],
) -> Result<(), DbError> {
    let mut named: Vec<(String, Expr)> = Vec::new();
    let mut arg_index = 0usize;
    for (index, name) in meta.arg_names.iter().enumerate() {
        let mode = meta.arg_modes.get(index).map(String::as_str).unwrap_or("i");
        if mode == "o" {
            continue;
        }
        if let Some(argument) = args.get(arg_index)
            && !name.is_empty()
        {
            named.push((name.clone(), argument.clone()));
        }
        arg_index += 1;
    }
    let positional: Vec<Expr> = args.to_vec();
    walk_select_mut(select, &mut |expr| {
        match &expr.kind {
            ExprKind::ColumnRef(reference) if reference.parts.len() == 1 => {
                let column_name = &reference.parts[0].value;
                if let Some((_, argument)) =
                    named.iter().find(|(param_name, _)| param_name == column_name)
                {
                    expr.kind = ExprKind::Nested(Box::new(argument.clone()));
                }
            }
            ExprKind::Parameter(index) => {
                let position = usize::try_from(*index)
                    .ok()
                    .and_then(|value| value.checked_sub(1));
                if let Some(argument) = position.and_then(|position| positional.get(position)) {
                    expr.kind = ExprKind::Nested(Box::new(argument.clone()));
                }
            }
            _ => {}
        }
        Ok(())
    })
}

// ---------------------------------------------------------------------------
// AST walking
// ---------------------------------------------------------------------------

pub(crate) fn walk_statement_mut<F>(statement: &mut Statement, visit: &mut F) -> Result<(), DbError>
where
    F: FnMut(&mut Expr) -> Result<(), DbError>,
{
    match statement {
        Statement::Select(select) => walk_select_mut(select, visit),
        Statement::Insert(insert) => {
            if let Some(with) = &mut insert.with {
                walk_with_mut(with, visit)?;
            }
            match &mut insert.source {
                InsertSource::Values(rows) => {
                    for row in rows {
                        for expr in row {
                            walk_expr_mut(expr, visit)?;
                        }
                    }
                }
                InsertSource::Select(select) => walk_select_mut(select, visit)?,
                InsertSource::DefaultValues => {}
            }
            if let Some(on_conflict) = &mut insert.on_conflict {
                if let Some(rusty_sql::ast::ConflictTarget::Expressions(items)) =
                    &mut on_conflict.target
                {
                    for item in items {
                        walk_expr_mut(&mut item.expr, visit)?;
                    }
                }
                if let Some(expr) = &mut on_conflict.target_where {
                    walk_expr_mut(expr, visit)?;
                }
                match &mut on_conflict.action {
                    rusty_sql::ast::ConflictAction::DoNothing => {}
                    rusty_sql::ast::ConflictAction::DoUpdate {
                        assignments,
                        where_clause,
                    } => {
                        for assignment in assignments {
                            walk_assignment_mut(assignment, visit)?;
                        }
                        if let Some(expr) = where_clause {
                            walk_expr_mut(expr, visit)?;
                        }
                    }
                }
            }
            for item in &mut insert.returning {
                walk_select_item_mut(item, visit)?;
            }
            Ok(())
        }
        Statement::Update(update) => {
            if let Some(with) = &mut update.with {
                walk_with_mut(with, visit)?;
            }
            for assignment in &mut update.assignments {
                walk_assignment_mut(assignment, visit)?;
            }
            for item in &mut update.from {
                walk_from_item_mut(item, visit)?;
            }
            if let Some(expr) = &mut update.selection {
                walk_expr_mut(expr, visit)?;
            }
            for item in &mut update.returning {
                walk_select_item_mut(item, visit)?;
            }
            Ok(())
        }
        Statement::Delete(delete) => {
            if let Some(with) = &mut delete.with {
                walk_with_mut(with, visit)?;
            }
            for item in &mut delete.using {
                walk_from_item_mut(item, visit)?;
            }
            if let Some(expr) = &mut delete.selection {
                walk_expr_mut(expr, visit)?;
            }
            for item in &mut delete.returning {
                walk_select_item_mut(item, visit)?;
            }
            Ok(())
        }
        Statement::Merge(merge) => {
            if let Some(with) = &mut merge.with {
                walk_with_mut(with, visit)?;
            }
            walk_from_relation_mut(&mut merge.source, visit)?;
            walk_expr_mut(&mut merge.on, visit)?;
            for when in &mut merge.whens {
                if let Some(condition) = &mut when.condition {
                    walk_expr_mut(condition, visit)?;
                }
                match &mut when.action {
                    MergeAction::Update { assignments } => {
                        for assignment in assignments {
                            walk_assignment_mut(assignment, visit)?;
                        }
                    }
                    MergeAction::Insert { values, .. } => {
                        for value in values {
                            walk_expr_mut(value, visit)?;
                        }
                    }
                    MergeAction::Delete | MergeAction::DoNothing => {}
                }
            }
            for item in &mut merge.returning {
                walk_select_item_mut(item, visit)?;
            }
            Ok(())
        }
        Statement::Explain(explain) => walk_statement_mut(&mut explain.statement, visit),
        Statement::Call(call) => {
            for argument in &mut call.args {
                walk_expr_mut(argument, visit)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn walk_with_mut<F>(with: &mut WithClause, visit: &mut F) -> Result<(), DbError>
where
    F: FnMut(&mut Expr) -> Result<(), DbError>,
{
    for cte in &mut with.ctes {
        walk_statement_mut(&mut cte.query, visit)?;
    }
    Ok(())
}

fn walk_select_mut<F>(select: &mut SelectStmt, visit: &mut F) -> Result<(), DbError>
where
    F: FnMut(&mut Expr) -> Result<(), DbError>,
{
    if let Some(with) = &mut select.with {
        walk_with_mut(with, visit)?;
    }
    walk_body_mut(&mut select.body, visit)?;
    for item in &mut select.order_by {
        walk_expr_mut(&mut item.expr, visit)?;
    }
    if let Some(expr) = &mut select.limit {
        walk_expr_mut(expr, visit)?;
    }
    if let Some(expr) = &mut select.offset {
        walk_expr_mut(expr, visit)?;
    }
    if let Some(fetch) = &mut select.fetch
        && let Some(expr) = &mut fetch.count
    {
        walk_expr_mut(expr, visit)?;
    }
    Ok(())
}

fn walk_body_mut<F>(body: &mut SelectBody, visit: &mut F) -> Result<(), DbError>
where
    F: FnMut(&mut Expr) -> Result<(), DbError>,
{
    match body {
        SelectBody::Simple(simple) => {
            if let Some(distinct) = &mut simple.distinct
                && let Some(expressions) = &mut distinct.on
            {
                for expr in expressions {
                    walk_expr_mut(expr, visit)?;
                }
            }
            for item in &mut simple.targets {
                walk_select_item_mut(item, visit)?;
            }
            for item in &mut simple.from {
                walk_from_item_mut(item, visit)?;
            }
            if let Some(expr) = &mut simple.selection {
                walk_expr_mut(expr, visit)?;
            }
            for item in &mut simple.group_by {
                walk_group_by_mut(item, visit)?;
            }
            if let Some(expr) = &mut simple.having {
                walk_expr_mut(expr, visit)?;
            }
            for window in &mut simple.window {
                walk_window_spec_mut(&mut window.spec, visit)?;
            }
            Ok(())
        }
        SelectBody::SetOp(operation) => {
            walk_body_mut(&mut operation.left, visit)?;
            walk_body_mut(&mut operation.right, visit)
        }
        SelectBody::Nested(select) => walk_select_mut(select, visit),
        SelectBody::Values { rows, .. } => {
            for row in rows {
                for expr in row {
                    walk_expr_mut(expr, visit)?;
                }
            }
            Ok(())
        }
    }
}

fn walk_select_item_mut<F>(item: &mut SelectItem, visit: &mut F) -> Result<(), DbError>
where
    F: FnMut(&mut Expr) -> Result<(), DbError>,
{
    if let SelectItemKind::Expr(expr) = &mut item.kind {
        walk_expr_mut(expr, visit)?;
    }
    Ok(())
}

fn walk_from_item_mut<F>(item: &mut FromItem, visit: &mut F) -> Result<(), DbError>
where
    F: FnMut(&mut Expr) -> Result<(), DbError>,
{
    walk_from_relation_mut(&mut item.relation, visit)?;
    for join in &mut item.joins {
        walk_from_relation_mut(&mut join.relation, visit)?;
        if let JoinConstraint::On(expr) = &mut join.constraint {
            walk_expr_mut(expr, visit)?;
        }
    }
    Ok(())
}

fn walk_from_relation_mut<F>(relation: &mut FromRelation, visit: &mut F) -> Result<(), DbError>
where
    F: FnMut(&mut Expr) -> Result<(), DbError>,
{
    match relation {
        FromRelation::Table { .. } => Ok(()),
        FromRelation::Subquery { query, .. } => walk_select_mut(query, visit),
        FromRelation::Function { call, .. } => walk_expr_mut(call, visit),
        FromRelation::TableSample {
            relation,
            percent,
            repeatable,
            ..
        } => {
            walk_from_relation_mut(relation, visit)?;
            walk_expr_mut(percent, visit)?;
            if let Some(expr) = repeatable {
                walk_expr_mut(expr, visit)?;
            }
            Ok(())
        }
        FromRelation::RowsFrom { functions, .. } => {
            for call in functions {
                walk_expr_mut(call, visit)?;
            }
            Ok(())
        }
        FromRelation::Join { item, .. } => walk_from_item_mut(item, visit),
    }
}

fn walk_group_by_mut<F>(item: &mut GroupByItem, visit: &mut F) -> Result<(), DbError>
where
    F: FnMut(&mut Expr) -> Result<(), DbError>,
{
    match &mut item.kind {
        GroupByItemKind::Expr(expr) => walk_expr_mut(expr, visit),
        GroupByItemKind::GroupingSets(items)
        | GroupByItemKind::Rollup(items)
        | GroupByItemKind::Cube(items) => {
            for item in items {
                walk_group_by_mut(item, visit)?;
            }
            Ok(())
        }
        GroupByItemKind::Empty => Ok(()),
    }
}

fn walk_assignment_mut<F>(
    assignment: &mut rusty_sql::ast::Assignment,
    visit: &mut F,
) -> Result<(), DbError>
where
    F: FnMut(&mut Expr) -> Result<(), DbError>,
{
    for subscript in &mut assignment.subscripts {
        if let Some(lower) = &mut subscript.lower {
            walk_expr_mut(lower, visit)?;
        }
        if let Some(upper) = &mut subscript.upper {
            walk_expr_mut(upper, visit)?;
        }
    }
    walk_expr_mut(&mut assignment.value, visit)
}

fn walk_window_spec_mut<F>(spec: &mut WindowSpec, visit: &mut F) -> Result<(), DbError>
where
    F: FnMut(&mut Expr) -> Result<(), DbError>,
{
    for expr in &mut spec.partition_by {
        walk_expr_mut(expr, visit)?;
    }
    for item in &mut spec.order_by {
        walk_expr_mut(&mut item.expr, visit)?;
    }
    if let Some(frame) = &mut spec.frame {
        walk_frame_bound_mut(&mut frame.start, visit)?;
        if let Some(end) = &mut frame.end {
            walk_frame_bound_mut(end, visit)?;
        }
    }
    Ok(())
}

fn walk_frame_bound_mut<F>(
    bound: &mut rusty_sql::ast::FrameBound,
    visit: &mut F,
) -> Result<(), DbError>
where
    F: FnMut(&mut Expr) -> Result<(), DbError>,
{
    match bound {
        rusty_sql::ast::FrameBound::Preceding(expr)
        | rusty_sql::ast::FrameBound::Following(expr) => walk_expr_mut(expr, visit),
        rusty_sql::ast::FrameBound::UnboundedPreceding
        | rusty_sql::ast::FrameBound::CurrentRow
        | rusty_sql::ast::FrameBound::UnboundedFollowing => Ok(()),
    }
}

fn walk_expr_mut<F>(expr: &mut Expr, visit: &mut F) -> Result<(), DbError>
where
    F: FnMut(&mut Expr) -> Result<(), DbError>,
{
    match &mut expr.kind {
        ExprKind::ColumnRef(_)
        | ExprKind::Literal(_)
        | ExprKind::CurrentDate
        | ExprKind::CurrentTime(_)
        | ExprKind::CurrentTimestamp(_)
        | ExprKind::LocalTime(_)
        | ExprKind::LocalTimestamp(_)
        | ExprKind::Parameter(_)
        | ExprKind::Default
        | ExprKind::Error => {}
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::IsNull { expr: inner, .. }
        | ExprKind::IsBool { expr: inner, .. }
        | ExprKind::FieldAccess { expr: inner, .. }
        | ExprKind::Collate { expr: inner, .. }
        | ExprKind::Nested(inner) => walk_expr_mut(inner, visit)?,
        ExprKind::Binary { left, right, .. }
        | ExprKind::IsDistinctFrom { left, right, .. }
        | ExprKind::NullIf { left, right } => {
            walk_expr_mut(left, visit)?;
            walk_expr_mut(right, visit)?;
        }
        ExprKind::Between {
            expr, low, high, ..
        } => {
            walk_expr_mut(expr, visit)?;
            walk_expr_mut(low, visit)?;
            walk_expr_mut(high, visit)?;
        }
        ExprKind::InList { expr, list, .. } => {
            walk_expr_mut(expr, visit)?;
            for item in list {
                walk_expr_mut(item, visit)?;
            }
        }
        ExprKind::InSubquery { expr, subquery, .. } => {
            walk_expr_mut(expr, visit)?;
            walk_select_mut(subquery, visit)?;
        }
        ExprKind::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            walk_expr_mut(expr, visit)?;
            walk_expr_mut(pattern, visit)?;
            if let Some(escape) = escape {
                walk_expr_mut(escape, visit)?;
            }
        }
        ExprKind::Case(case) => {
            if let Some(operand) = &mut case.operand {
                walk_expr_mut(operand, visit)?;
            }
            for when in &mut case.whens {
                walk_expr_mut(&mut when.condition, visit)?;
                walk_expr_mut(&mut when.result, visit)?;
            }
            if let Some(else_result) = &mut case.else_result {
                walk_expr_mut(else_result, visit)?;
            }
        }
        ExprKind::Cast { expr: inner, type_name } => {
            walk_expr_mut(inner, visit)?;
            walk_type_name_mut(type_name, visit)?;
        }
        ExprKind::Subscript {
            expr,
            lower,
            upper,
            ..
        } => {
            walk_expr_mut(expr, visit)?;
            if let Some(lower) = lower {
                walk_expr_mut(lower, visit)?;
            }
            if let Some(upper) = upper {
                walk_expr_mut(upper, visit)?;
            }
        }
        ExprKind::Function(call) => {
            for argument in &mut call.args {
                let FunctionArg::Expr(argument) = argument;
                walk_expr_mut(argument, visit)?;
            }
            for item in &mut call.order_by {
                walk_expr_mut(&mut item.expr, visit)?;
            }
            for item in &mut call.within_group {
                walk_expr_mut(&mut item.expr, visit)?;
            }
            if let Some(filter) = &mut call.filter {
                walk_expr_mut(filter, visit)?;
            }
            if let Some(over) = &mut call.over {
                match over.as_mut() {
                    WindowRef::Named(_) => {}
                    WindowRef::Spec(spec) => walk_window_spec_mut(spec, visit)?,
                }
            }
        }
        ExprKind::Coalesce(items)
        | ExprKind::Greatest(items)
        | ExprKind::Grouping(items)
        | ExprKind::Least(items)
        | ExprKind::Array(items)
        | ExprKind::Row(items) => {
            for item in items {
                walk_expr_mut(item, visit)?;
            }
        }
        ExprKind::ArraySubquery(query)
        | ExprKind::Subquery(query)
        | ExprKind::Exists(query) => walk_select_mut(query, visit)?,
        ExprKind::AnyAll(any_all) => {
            walk_expr_mut(&mut any_all.left, visit)?;
            match &mut any_all.right {
                rusty_sql::ast::AnyAllRight::Array(array) => walk_expr_mut(array, visit)?,
                rusty_sql::ast::AnyAllRight::Subquery(subquery) => {
                    walk_select_mut(subquery, visit)?;
                }
            }
        }
        ExprKind::Interval(interval) => {
            if let Some(precision) = &mut interval.precision {
                walk_expr_mut(precision, visit)?;
            }
        }
        ExprKind::TypedLiteral(typed) => walk_type_name_mut(&mut typed.type_name, visit)?,
        ExprKind::JsonFunction(function) => {
            walk_expr_mut(&mut function.context, visit)?;
            walk_expr_mut(&mut function.path, visit)?;
            if let Some(behavior) = &mut function.on_empty
                && let Some(inner) = &mut behavior.expr
            {
                walk_expr_mut(inner, visit)?;
            }
            if let Some(behavior) = &mut function.on_error
                && let Some(inner) = &mut behavior.expr
            {
                walk_expr_mut(inner, visit)?;
            }
        }
        ExprKind::JsonTable(table) => {
            walk_expr_mut(&mut table.context, visit)?;
            walk_expr_mut(&mut table.path, visit)?;
            for column in &mut table.columns {
                if let Some(path) = &mut column.path {
                    walk_expr_mut(path, visit)?;
                }
            }
            if let Some(behavior) = &mut table.on_error
                && let Some(inner) = &mut behavior.expr
            {
                walk_expr_mut(inner, visit)?;
            }
        }
    }
    visit(expr)
}

fn walk_type_name_mut<F>(type_name: &mut TypeName, visit: &mut F) -> Result<(), DbError>
where
    F: FnMut(&mut Expr) -> Result<(), DbError>,
{
    for modifier in &mut type_name.modifiers {
        walk_expr_mut(modifier, visit)?;
    }
    for dimension in type_name.array_dims.iter_mut().flatten() {
        walk_expr_mut(dimension, visit)?;
    }
    Ok(())
}
