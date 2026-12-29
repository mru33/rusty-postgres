//! Rewrites set-returning functions in `SELECT` target lists into `FROM`
//! items so the planner and executor evaluate them as function scans.
//!
//! The built-in set-returning functions return an array value, so the planner
//! only expands them into rows when they appear in `FROM`. Before planning,
//! direct calls to a known set-returning function in a target list are moved
//! into a `LATERAL` `FROM` item and the target item is replaced by a column
//! reference. Multiple set-returning target items become one `ROWS FROM`
//! item, which gives PostgreSQL's row-by-row (zip) expansion.

use std::collections::BTreeSet;

use rusty_sql::ast::{
    Alias, AnyAllRight, ColumnRef, Expr, ExprKind, FromItem, FromRelation, FunctionCall,
    GroupByItem, GroupByItemKind, Ident, InsertSource, JoinConstraint, SelectBody, SelectItem,
    SelectItemKind, SelectStmt, Statement, WindowSpec,
};

use crate::error::DbError;

/// Returns whether `name` is a function that PostgreSQL expands into rows when
/// it appears in a `SELECT` target list.
pub(crate) fn is_set_returning_name(name: &str) -> bool {
    matches!(
        name,
        "generate_series"
            | "generate_subscripts"
            | "unnest"
            | "string_to_table"
            | "regexp_split_to_table"
            | "regexp_matches"
            | "json_each"
            | "json_each_text"
            | "jsonb_each"
            | "jsonb_each_text"
            | "json_array_elements"
            | "json_array_elements_text"
            | "jsonb_array_elements"
            | "jsonb_array_elements_text"
            | "json_object_keys"
            | "jsonb_object_keys"
            | "jsonb_path_query"
            | "jsonb_path_query_tz"
            | "json_populate_recordset"
            | "jsonb_populate_recordset"
            | "json_to_recordset"
            | "jsonb_to_recordset"
    )
}

/// Returns whether `name` is a JSON recordset conversion function.
fn is_recordset_name(name: &str) -> bool {
    matches!(
        name,
        "json_populate_recordset"
            | "jsonb_populate_recordset"
            | "json_to_recordset"
            | "jsonb_to_recordset"
    )
}

/// Returns the target-list function call when `expr` is a direct,
/// unadorned call to a set-returning function.
fn direct_srf_call(expr: &Expr) -> Option<&FunctionCall> {
    let ExprKind::Function(call) = &expr.kind else {
        return None;
    };
    if call.over.is_some()
        || call.filter.is_some()
        || call.star
        || call.distinct
        || !call.order_by.is_empty()
        || !call.within_group.is_empty()
    {
        return None;
    }
    let name = call.name.last()?.value.to_ascii_lowercase();
    is_set_returning_name(&name).then_some(call)
}

/// Returns whether `statement` has a `SELECT` target list with a direct
/// set-returning function call that [`rewrite_statement`] will rewrite.
pub(crate) fn statement_has_target_srf(statement: &Statement) -> bool {
    match statement {
        Statement::Select(select) => select_has_target_srf(select),
        Statement::Explain(explain) => statement_has_target_srf(&explain.statement),
        Statement::Insert(insert) => match &insert.source {
            InsertSource::Select(select) => select_has_target_srf(select),
            InsertSource::Values(_) | InsertSource::DefaultValues => false,
        },
        Statement::CreateTableAs(create) => select_has_target_srf(&create.query),
        Statement::CreateMaterializedView(create) => select_has_target_srf(&create.query),
        Statement::CreateView(create) => select_has_target_srf(&create.query),
        _ => false,
    }
}

fn select_has_target_srf(select: &SelectStmt) -> bool {
    if let Some(with) = &select.with
        && with
            .ctes
            .iter()
            .any(|cte| statement_has_target_srf(&cte.query))
    {
        return true;
    }
    body_has_target_srf(&select.body)
}

fn body_has_target_srf(body: &SelectBody) -> bool {
    match body {
        SelectBody::Simple(simple) => {
            simple.targets.iter().any(|item| match &item.kind {
                SelectItemKind::Expr(expr) => direct_srf_call(expr).is_some(),
                SelectItemKind::Wildcard { .. } => false,
            }) || simple.from.iter().any(from_item_has_subquery_srf)
        }
        SelectBody::SetOp(operation) => {
            body_has_target_srf(&operation.left) || body_has_target_srf(&operation.right)
        }
        SelectBody::Nested(select) => select_has_target_srf(select),
        SelectBody::Values { .. } => false,
    }
}

fn from_item_has_subquery_srf(item: &FromItem) -> bool {
    from_relation_has_subquery_srf(&item.relation)
        || item
            .joins
            .iter()
            .any(|join| from_relation_has_subquery_srf(&join.relation))
}

fn from_relation_has_subquery_srf(relation: &FromRelation) -> bool {
    match relation {
        FromRelation::Table { .. } => false,
        FromRelation::Subquery { query, .. } => select_has_target_srf(query),
        FromRelation::Function { .. } | FromRelation::RowsFrom { .. } => false,
        FromRelation::TableSample { relation, .. } => from_relation_has_subquery_srf(relation),
        FromRelation::Join { item, .. } => from_item_has_subquery_srf(item),
    }
}

/// Rewrites set-returning function calls in the target lists of `statement`
/// into `FROM` items.
pub(crate) fn rewrite_statement(statement: &mut Statement) -> Result<(), DbError> {
    match statement {
        Statement::Select(select) => rewrite_select(select),
        Statement::Explain(explain) => rewrite_statement(&mut explain.statement),
        Statement::Insert(insert) => {
            if let InsertSource::Select(select) = &mut insert.source {
                rewrite_select(select)?;
            }
            Ok(())
        }
        Statement::CreateTableAs(create) => rewrite_select(&mut create.query),
        Statement::CreateMaterializedView(create) => rewrite_select(&mut create.query),
        Statement::CreateView(create) => rewrite_select(&mut create.query),
        _ => Ok(()),
    }
}

fn rewrite_select(select: &mut SelectStmt) -> Result<(), DbError> {
    if let Some(with) = &mut select.with {
        for cte in &mut with.ctes {
            rewrite_statement(&mut cte.query)?;
        }
    }
    rewrite_body(&mut select.body)?;
    for item in &mut select.order_by {
        rewrite_expr_subqueries(&mut item.expr)?;
    }
    if let Some(expr) = &mut select.limit {
        rewrite_expr_subqueries(expr)?;
    }
    if let Some(expr) = &mut select.offset {
        rewrite_expr_subqueries(expr)?;
    }
    if let Some(fetch) = &mut select.fetch
        && let Some(count) = &mut fetch.count
    {
        rewrite_expr_subqueries(count)?;
    }
    Ok(())
}

fn rewrite_body(body: &mut SelectBody) -> Result<(), DbError> {
    match body {
        SelectBody::Simple(simple) => rewrite_simple(simple),
        SelectBody::SetOp(operation) => {
            rewrite_body(&mut operation.left)?;
            rewrite_body(&mut operation.right)
        }
        SelectBody::Nested(select) => rewrite_select(select),
        SelectBody::Values { rows, .. } => {
            for row in rows {
                for expr in row {
                    rewrite_expr_subqueries(expr)?;
                }
            }
            Ok(())
        }
    }
}

fn rewrite_simple(simple: &mut rusty_sql::ast::SimpleSelect) -> Result<(), DbError> {
    let srf_indexes: Vec<usize> = simple
        .targets
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match &item.kind {
            SelectItemKind::Expr(expr) => direct_srf_call(expr).map(|_| index),
            SelectItemKind::Wildcard { .. } => None,
        })
        .collect();

    let single_recordset = if srf_indexes.len() == 1 {
        let index = srf_indexes[0];
        match &simple.targets[index].kind {
            SelectItemKind::Expr(expr) => direct_srf_call(expr).is_some_and(|call| {
                call.name
                    .last()
                    .is_some_and(|part| is_recordset_name(&part.value.to_ascii_lowercase()))
            }),
            SelectItemKind::Wildcard { .. } => false,
        }
    } else {
        false
    };

    if single_recordset {
        let index = srf_indexes[0];
        let item = &simple.targets[index];
        let SelectItemKind::Expr(expr) = &item.kind else {
            unreachable!("recordset target is an expression");
        };
        let basename = match &expr.kind {
            ExprKind::Function(call) => call
                .name
                .last()
                .map(|part| part.value.clone())
                .unwrap_or_default(),
            _ => String::new(),
        };
        let output_ident = match &item.alias {
            Some(alias) => alias.clone(),
            None => Ident {
                value: basename,
                quoted: false,
                span: item.span,
            },
        };
        let alias_name = unique_from_alias(&simple.from);
        let alias_ident = Ident {
            value: alias_name,
            quoted: false,
            span: simple.span,
        };
        let alias = Alias {
            name: alias_ident.clone(),
            columns: Vec::new(),
            column_types: Vec::new(),
            span: simple.span,
        };
        simple.from.push(FromItem {
            relation: FromRelation::Function {
                call: expr.clone(),
                with_ordinality: false,
                lateral: true,
                alias: Some(alias),
            },
            joins: Vec::new(),
            span: expr.span,
        });
        simple.targets[index] = SelectItem {
            kind: SelectItemKind::Expr(Expr {
                kind: ExprKind::ColumnRef(ColumnRef {
                    parts: vec![alias_ident],
                }),
                span: expr.span,
            }),
            alias: Some(output_ident),
            span: item.span,
        };
    } else if !srf_indexes.is_empty() {
        let alias_name = unique_from_alias(&simple.from);
        let alias_ident = Ident {
            value: alias_name,
            quoted: false,
            span: simple.span,
        };
        let mut calls = Vec::with_capacity(srf_indexes.len());
        let mut column_aliases = Vec::with_capacity(srf_indexes.len());
        let mut internal_names = Vec::with_capacity(srf_indexes.len());
        let mut output_idents = Vec::with_capacity(srf_indexes.len());
        let mut spans = Vec::with_capacity(srf_indexes.len());
        for (position, &index) in srf_indexes.iter().enumerate() {
            let item = &simple.targets[index];
            let SelectItemKind::Expr(expr) = &item.kind else {
                continue;
            };
            let Some(call) = direct_srf_call(expr) else {
                continue;
            };
            let basename = call
                .name
                .last()
                .map(|part| part.value.clone())
                .unwrap_or_default();
            let output_ident = match &item.alias {
                Some(alias) => alias.clone(),
                None => Ident {
                    value: basename,
                    quoted: false,
                    span: item.span,
                },
            };
            let internal_name = format!("_rusty_srf_col_{}", position + 1);
            calls.push(expr.clone());
            column_aliases.push(Ident {
                value: internal_name.clone(),
                quoted: true,
                span: expr.span,
            });
            internal_names.push(internal_name);
            output_idents.push(output_ident);
            spans.push(item.span);
        }

        let alias = Alias {
            name: alias_ident.clone(),
            columns: column_aliases,
            column_types: Vec::new(),
            span: simple.span,
        };
        let call_span = calls.first().map_or(simple.span, |call| call.span);
        let relation = if calls.len() == 1 {
            FromRelation::Function {
                call: calls[0].clone(),
                with_ordinality: false,
                lateral: true,
                alias: Some(alias),
            }
        } else {
            FromRelation::RowsFrom {
                functions: calls,
                with_ordinality: false,
                lateral: true,
                alias: Some(alias),
            }
        };
        simple.from.push(FromItem {
            relation,
            joins: Vec::new(),
            span: call_span,
        });

        for (position, &index) in srf_indexes.iter().enumerate() {
            let span = spans[position];
            let column_ident = Ident {
                value: internal_names[position].clone(),
                quoted: true,
                span,
            };
            simple.targets[index] = SelectItem {
                kind: SelectItemKind::Expr(Expr {
                    kind: ExprKind::ColumnRef(ColumnRef {
                        parts: vec![alias_ident.clone(), column_ident],
                    }),
                    span,
                }),
                alias: Some(output_idents[position].clone()),
                span,
            };
        }
    }

    for item in &mut simple.targets {
        if let SelectItemKind::Expr(expr) = &mut item.kind {
            rewrite_expr_subqueries(expr)?;
        }
    }
    for item in &mut simple.from {
        rewrite_from_item(item)?;
    }
    if let Some(expr) = &mut simple.selection {
        rewrite_expr_subqueries(expr)?;
    }
    for item in &mut simple.group_by {
        rewrite_group_by(item)?;
    }
    if let Some(expr) = &mut simple.having {
        rewrite_expr_subqueries(expr)?;
    }
    if let Some(distinct) = &mut simple.distinct
        && let Some(expressions) = &mut distinct.on
    {
        for expr in expressions {
            rewrite_expr_subqueries(expr)?;
        }
    }
    for window in &mut simple.window {
        rewrite_window_spec(&mut window.spec)?;
    }
    Ok(())
}

fn unique_from_alias(from: &[FromItem]) -> String {
    let mut names = BTreeSet::new();
    for item in from {
        collect_from_names(item, &mut names);
    }
    if !names.contains("_rusty_srf") {
        return "_rusty_srf".to_owned();
    }
    let mut suffix = 1usize;
    loop {
        let candidate = format!("_rusty_srf_{suffix}");
        if !names.contains(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

fn collect_from_names(item: &FromItem, names: &mut BTreeSet<String>) {
    collect_relation_names(&item.relation, names);
    for join in &item.joins {
        collect_relation_names(&join.relation, names);
    }
}

fn collect_relation_names(relation: &FromRelation, names: &mut BTreeSet<String>) {
    match relation {
        FromRelation::Table { name, alias, .. } => {
            if let Some(alias) = alias {
                names.insert(alias.name.value.clone());
            }
            if let Some(part) = name.last() {
                names.insert(part.value.clone());
            }
        }
        FromRelation::Subquery { alias, .. }
        | FromRelation::Function { alias, .. }
        | FromRelation::RowsFrom { alias, .. } => {
            if let Some(alias) = alias {
                names.insert(alias.name.value.clone());
            }
        }
        FromRelation::TableSample {
            relation, alias, ..
        } => {
            collect_relation_names(relation, names);
            if let Some(alias) = alias {
                names.insert(alias.name.value.clone());
            }
        }
        FromRelation::Join { item, alias } => {
            collect_from_names(item, names);
            if let Some(alias) = alias {
                names.insert(alias.name.value.clone());
            }
        }
    }
}

fn rewrite_from_item(item: &mut FromItem) -> Result<(), DbError> {
    rewrite_from_relation(&mut item.relation)?;
    for join in &mut item.joins {
        rewrite_from_relation(&mut join.relation)?;
        if let JoinConstraint::On(condition) = &mut join.constraint {
            rewrite_expr_subqueries(condition)?;
        }
    }
    Ok(())
}

fn rewrite_from_relation(relation: &mut FromRelation) -> Result<(), DbError> {
    match relation {
        FromRelation::Table { .. } => Ok(()),
        FromRelation::Subquery { query, .. } => rewrite_select(query),
        FromRelation::Function { call, .. } => rewrite_expr_subqueries(call),
        FromRelation::TableSample {
            relation,
            percent,
            repeatable,
            ..
        } => {
            rewrite_from_relation(relation)?;
            rewrite_expr_subqueries(percent)?;
            if let Some(expr) = repeatable {
                rewrite_expr_subqueries(expr)?;
            }
            Ok(())
        }
        FromRelation::RowsFrom { functions, .. } => {
            for call in functions {
                rewrite_expr_subqueries(call)?;
            }
            Ok(())
        }
        FromRelation::Join { item, .. } => rewrite_from_item(item),
    }
}

fn rewrite_group_by(item: &mut GroupByItem) -> Result<(), DbError> {
    match &mut item.kind {
        GroupByItemKind::Expr(expr) => rewrite_expr_subqueries(expr),
        GroupByItemKind::GroupingSets(items)
        | GroupByItemKind::Rollup(items)
        | GroupByItemKind::Cube(items) => {
            for item in items {
                rewrite_group_by(item)?;
            }
            Ok(())
        }
        GroupByItemKind::Empty => Ok(()),
    }
}

fn rewrite_window_spec(spec: &mut WindowSpec) -> Result<(), DbError> {
    for expr in &mut spec.partition_by {
        rewrite_expr_subqueries(expr)?;
    }
    for item in &mut spec.order_by {
        rewrite_expr_subqueries(&mut item.expr)?;
    }
    if let Some(frame) = &mut spec.frame {
        rewrite_frame_bound(&mut frame.start)?;
        if let Some(end) = &mut frame.end {
            rewrite_frame_bound(end)?;
        }
    }
    Ok(())
}

fn rewrite_frame_bound(bound: &mut rusty_sql::ast::FrameBound) -> Result<(), DbError> {
    match bound {
        rusty_sql::ast::FrameBound::Preceding(expr)
        | rusty_sql::ast::FrameBound::Following(expr) => rewrite_expr_subqueries(expr),
        rusty_sql::ast::FrameBound::UnboundedPreceding
        | rusty_sql::ast::FrameBound::CurrentRow
        | rusty_sql::ast::FrameBound::UnboundedFollowing => Ok(()),
    }
}

fn rewrite_expr_subqueries(expr: &mut Expr) -> Result<(), DbError> {
    crate::user_functions::walk_expr_mut(expr, &mut |node| match &mut node.kind {
        ExprKind::Subquery(query) | ExprKind::Exists(query) | ExprKind::ArraySubquery(query) => {
            rewrite_select(query)
        }
        ExprKind::InSubquery { subquery, .. } => rewrite_select(subquery),
        ExprKind::AnyAll(any_all) => match &mut any_all.right {
            AnyAllRight::Array(_) => Ok(()),
            AnyAllRight::Subquery(query) => rewrite_select(query),
        },
        _ => Ok(()),
    })
}
