//! Expansion of user-defined SQL function calls in parsed statements.
//!
//! The planner only knows the built-in function registry, so calls to
//! functions created with `CREATE FUNCTION` are replaced by their body before
//! planning. A SQL function body is parsed as a query (wrapping bare
//! expressions in `SELECT`), parameter references are replaced with the call
//! arguments, and the result is either inlined as a single expression or kept
//! as a scalar subquery.

use std::collections::BTreeMap;

use rusty_catalog::{Catalog, FunctionEntry, ObjectAddress, PG_PROC_RELATION, Privilege};
use rusty_sql::ast::{
    Alias, BinaryOp, CaseExpr, ColumnRef, Expr, ExprKind, FromItem, FromRelation, FunctionArg,
    FunctionCall, GroupByItem, GroupByItemKind, Ident, InsertSource, JoinConstraint, Literal,
    MergeAction, ObjectName, SelectBody, SelectItem, SelectItemKind, SelectStmt, Statement,
    TypeName, WhenClause, WithClause, WindowRef, WindowSpec,
};
use rusty_sql::Span;
use rusty_types::Datum;
use rusty_types::oid;

use crate::ddl::FunctionMeta;
use crate::error::{DbError, sqlstate};
use crate::guc::GucMap;
use crate::state::SessionState;

/// Maximum nesting depth of expanded function calls.
pub(crate) const MAX_FUNCTION_DEPTH: usize = 8;

/// The `record` type OID, used by `RETURNS TABLE` functions.
const OID_RECORD: u32 = 2249;

/// Executes a PL/pgSQL function on behalf of the statement expander.
pub(crate) trait PlpgsqlRunner {
    /// Runs `meta` as `user` with the already evaluated `args` and returns its value.
    fn call_function(
        &mut self,
        meta: &FunctionMeta,
        args: &[Datum],
        user: &str,
    ) -> Result<Datum, DbError>;
    /// Runs the set-returning `meta` as `user` with the already evaluated
    /// `args` and returns the rows emitted by `RETURN NEXT` and `RETURN QUERY`.
    fn call_set_function(
        &mut self,
        meta: &FunctionMeta,
        args: &[Datum],
        user: &str,
    ) -> Result<Vec<Vec<Datum>>, DbError>;
}

/// What the expander does when it encounters a PL/pgSQL function call.
pub(crate) enum PlpgsqlAction<'a> {
    /// Replace the call with a typed NULL, used while describing a statement.
    Describe,
    /// Evaluate the call now.
    Call(&'a mut dyn PlpgsqlRunner),
}

/// Runtime information needed to expand function calls.
pub(crate) struct ExpandOptions<'a> {
    /// Bound parameters of the statement, used to evaluate constant arguments.
    pub params: Vec<Datum>,
    /// Authenticated user name, for argument evaluation.
    pub user: String,
    /// Current database name, for argument evaluation.
    pub database: String,
    /// Backend process id, for argument evaluation.
    pub backend_pid: i32,
    /// How PL/pgSQL calls are handled.
    pub plpgsql: PlpgsqlAction<'a>,
}

/// Replaces calls to user-defined functions in `statement` with their bodies.
///
/// When `options` is `None` calls to PL/pgSQL functions are left untouched so
/// a later pass with a runtime can execute them.
pub(crate) fn expand_statement<'a>(
    functions: &BTreeMap<u32, FunctionMeta>,
    catalog: &Catalog,
    user: &str,
    statement: &mut Statement,
    options: Option<ExpandOptions<'a>>,
) -> Result<(), DbError> {
    let mut expander = Expander {
        functions,
        catalog,
        effective_user: user.to_owned(),
        options,
    };
    expander.rewrite_statement_srfs(statement, 0)?;
    walk_statement_mut(statement, &mut |expr| expander.expand_node(expr, 0))
}

/// Checks that `user` may execute the function `entry`.
///
/// Built-in functions are not catalog entries and are not checked here.
pub(crate) fn check_function_privilege(
    catalog: &Catalog,
    user: &str,
    entry: &FunctionEntry,
) -> Result<(), DbError> {
    let Ok(role) = catalog.role(user) else {
        return Ok(());
    };
    let allowed = catalog
        .has_privilege(
            role.oid,
            ObjectAddress::new(PG_PROC_RELATION, entry.oid),
            Privilege::Execute,
        )
        .unwrap_or(false);
    if allowed {
        Ok(())
    } else {
        Err(DbError::new(
            "42501",
            format!("permission denied for function {}", entry.name),
        ))
    }
}

/// Returns whether `statement` calls a user-defined function.
pub(crate) fn statement_uses_function(
    functions: &BTreeMap<u32, FunctionMeta>,
    catalog: &Catalog,
    statement: &Statement,
) -> bool {
    let mut probe = statement.clone();
    let expander = Expander {
        functions,
        catalog,
        effective_user: String::new(),
        options: None,
    };
    let mut found = false;
    let _ = walk_statement_mut(&mut probe, &mut |expr| {
        if let ExprKind::Function(call) = &expr.kind {
            let has_named = call
                .args
                .iter()
                .any(|arg| matches!(arg, FunctionArg::Named { .. }));
            if has_named {
                if expander.function_name_exists(&call.name) {
                    found = true;
                }
            } else if expander.resolve_call(call).ok().flatten().is_some() {
                found = true;
            }
        }
        Ok(())
    });
    found
}

struct Expander<'a, 'r> {
    functions: &'a BTreeMap<u32, FunctionMeta>,
    catalog: &'a Catalog,
    /// Role whose privileges apply while expanding the current function body.
    effective_user: String,
    options: Option<ExpandOptions<'r>>,
}

/// Returns the role whose privileges apply while running `meta`, starting
/// from `current_user`.
pub(crate) fn effective_user(
    catalog: &Catalog,
    current_user: &str,
    meta: &FunctionMeta,
) -> String {
    if meta.security_definer {
        if let Ok(role) = catalog.role_by_oid(meta.entry.owner) {
            return role.name.clone();
        }
    }
    current_user.to_owned()
}

/// Returns the names of the input parameters of `meta`, aligned with
/// `meta.entry.arg_types`. Unnamed parameters have an empty name.
fn input_parameter_names(meta: &FunctionMeta) -> Vec<&str> {
    let parameter_count = meta.entry.arg_types.len();
    let mut names = Vec::with_capacity(parameter_count);
    for (index, name) in meta.arg_names.iter().enumerate() {
        let mode = meta.arg_modes.get(index).map(String::as_str).unwrap_or("i");
        if mode == "o" {
            continue;
        }
        names.push(name.as_str());
    }
    while names.len() < parameter_count {
        names.push("");
    }
    names.truncate(parameter_count);
    names
}

/// Matches a call's positional and named arguments to the parameters of
/// `meta`, filling omitted parameters with their defaults.
///
/// Returns the rewritten positional call and whether any default was used.
fn instantiate_call(
    call: &FunctionCall,
    meta: &FunctionMeta,
) -> Result<(FunctionCall, bool), DbError> {
    let parameter_count = meta.entry.arg_types.len();
    let names = input_parameter_names(meta);
    let mut slots: Vec<Option<Expr>> = vec![None; parameter_count];
    let mut next_positional = 0usize;
    let mut named_seen = false;
    for arg in &call.args {
        match arg {
            FunctionArg::Expr(expr) => {
                if named_seen {
                    return Err(DbError::new(
                        sqlstate::SYNTAX_ERROR,
                        "positional argument cannot follow named argument",
                    ));
                }
                if next_positional >= parameter_count {
                    return Err(DbError::new(
                        sqlstate::UNDEFINED_FUNCTION,
                        format!(
                            "function {}({}) does not exist",
                            meta.entry.name,
                            call.args.len()
                        ),
                    ));
                }
                slots[next_positional] = Some(expr.clone());
                next_positional += 1;
            }
            FunctionArg::Named { name, value } => {
                named_seen = true;
                let Some(index) = names
                    .iter()
                    .position(|candidate| !candidate.is_empty() && *candidate == name.value)
                else {
                    return Err(DbError::new(
                        sqlstate::UNDEFINED_FUNCTION,
                        format!(
                            "function {} has no parameter named \"{}\"",
                            meta.entry.name, name.value
                        ),
                    ));
                };
                if slots[index].is_some() {
                    return Err(DbError::new(
                        sqlstate::SYNTAX_ERROR,
                        format!("argument name \"{}\" used more than once", name.value),
                    ));
                }
                slots[index] = Some(value.clone());
            }
        }
    }
    let mut uses_defaults = false;
    for (index, slot) in slots.iter_mut().enumerate() {
        if slot.is_some() {
            continue;
        }
        let default_sql = meta
            .arg_defaults
            .get(index)
            .and_then(|default| default.as_deref());
        let Some(default_sql) = default_sql else {
            return Err(DbError::new(
                sqlstate::UNDEFINED_FUNCTION,
                format!(
                    "function {}({}) does not exist",
                    meta.entry.name,
                    call.args.len()
                ),
            ));
        };
        *slot = Some(parse_default_expression(default_sql)?);
        uses_defaults = true;
    }
    let mut filled = call.clone();
    filled.args = slots
        .into_iter()
        .map(|slot| FunctionArg::Expr(slot.expect("slot filled")))
        .collect();
    Ok((filled, uses_defaults))
}

impl Expander<'_, '_> {
    /// Returns the effective role for calling `meta` from the current context.
    fn callee_user(&self, meta: &FunctionMeta) -> String {
        effective_user(self.catalog, &self.effective_user, meta)
    }

    /// Runs `f` with `user` installed as the effective role, restoring the
    /// previous role afterwards even on error.
    fn with_effective_user<R>(
        &mut self,
        user: String,
        f: impl FnOnce(&mut Self) -> Result<R, DbError>,
    ) -> Result<R, DbError> {
        let previous = std::mem::replace(&mut self.effective_user, user);
        let result = f(self);
        self.effective_user = previous;
        result
    }

    fn expand_node(&mut self, expr: &mut Expr, depth: usize) -> Result<(), DbError> {
        let ExprKind::Function(call) = &expr.kind else {
            return Ok(());
        };
        let Some((meta, call)) = self.resolve_call(call)? else {
            return Ok(());
        };
        check_function_privilege(self.catalog, &self.effective_user, &meta.entry)?;
        if depth >= MAX_FUNCTION_DEPTH {
            return Err(DbError::new("54001", "stack depth limit exceeded"));
        }
        let replacement = self.expand_call(&call, &meta, depth)?;
        expr.kind = replacement;
        Ok(())
    }

    fn function_name_exists(&self, name: &ObjectName) -> bool {
        let Some(function_name) = name.parts.last().map(|part| part.value.as_str()) else {
            return false;
        };
        self.functions
            .values()
            .any(|meta| !meta.is_procedure && meta.entry.name == function_name)
    }

    fn resolve_call(
        &self,
        call: &FunctionCall,
    ) -> Result<Option<(FunctionMeta, FunctionCall)>, DbError> {
        let Some(function_name) = call.name.parts.last().map(|part| part.value.as_str()) else {
            return Ok(None);
        };
        let schema = if call.name.parts.len() >= 2 {
            Some(call.name.parts[call.name.parts.len() - 2].value.as_str())
        } else {
            None
        };
        let has_named = call
            .args
            .iter()
            .any(|arg| matches!(arg, FunctionArg::Named { .. }));
        let mut exact: Option<(FunctionMeta, FunctionCall)> = None;
        let mut with_defaults: Option<(FunctionMeta, FunctionCall)> = None;
        let mut named_error: Option<DbError> = None;
        let mut name_matched = false;
        for meta in self.functions.values() {
            if meta.is_procedure || meta.entry.name != function_name {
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
            name_matched = true;
            match instantiate_call(call, meta) {
                Ok((filled, uses_defaults)) => {
                    let slot = if uses_defaults {
                        &mut with_defaults
                    } else {
                        &mut exact
                    };
                    let replace = match slot.as_ref() {
                        Some((existing, _)) => {
                            meta.entry.oid.value() < existing.entry.oid.value()
                        }
                        None => true,
                    };
                    if replace {
                        *slot = Some((meta.clone(), filled));
                    }
                }
                Err(error) => {
                    if has_named && named_error.is_none() {
                        named_error = Some(error);
                    }
                }
            }
        }
        if let Some(found) = exact.or(with_defaults) {
            return Ok(Some(found));
        }
        if has_named && name_matched {
            return Err(named_error.unwrap_or_else(|| {
                DbError::new(
                    sqlstate::UNDEFINED_FUNCTION,
                    format!("function {function_name} does not exist"),
                )
            }));
        }
        Ok(None)
    }

    /// Rewrites every `FROM` entry that calls a user-defined set-returning
    /// function into a subquery over the expanded function body.
    fn rewrite_statement_srfs(
        &mut self,
        statement: &mut Statement,
        depth: usize,
    ) -> Result<(), DbError> {
        match statement {
            Statement::Select(select) => self.rewrite_select_srfs(select, depth),
            Statement::Insert(insert) => {
                if let Some(with) = &mut insert.with {
                    self.rewrite_with_srfs(with, depth)?;
                }
                match &mut insert.source {
                    InsertSource::Values(rows) => {
                        for row in rows {
                            for expr in row {
                                self.rewrite_expr_srfs(expr, depth)?;
                            }
                        }
                    }
                    InsertSource::Select(select) => self.rewrite_select_srfs(select, depth)?,
                    InsertSource::DefaultValues => {}
                }
                if let Some(on_conflict) = &mut insert.on_conflict {
                    if let Some(rusty_sql::ast::ConflictTarget::Expressions(items)) =
                        &mut on_conflict.target
                    {
                        for item in items {
                            self.rewrite_expr_srfs(&mut item.expr, depth)?;
                        }
                    }
                    if let Some(expr) = &mut on_conflict.target_where {
                        self.rewrite_expr_srfs(expr, depth)?;
                    }
                    match &mut on_conflict.action {
                        rusty_sql::ast::ConflictAction::DoNothing => {}
                        rusty_sql::ast::ConflictAction::DoUpdate {
                            assignments,
                            where_clause,
                        } => {
                            for assignment in assignments {
                                self.rewrite_assignment_srfs(assignment, depth)?;
                            }
                            if let Some(expr) = where_clause {
                                self.rewrite_expr_srfs(expr, depth)?;
                            }
                        }
                    }
                }
                for item in &mut insert.returning {
                    self.rewrite_select_item_srfs(item, depth)?;
                }
                Ok(())
            }
            Statement::Update(update) => {
                if let Some(with) = &mut update.with {
                    self.rewrite_with_srfs(with, depth)?;
                }
                for assignment in &mut update.assignments {
                    self.rewrite_assignment_srfs(assignment, depth)?;
                }
                for item in &mut update.from {
                    self.rewrite_from_item_srfs(item, depth)?;
                }
                if let Some(expr) = &mut update.selection {
                    self.rewrite_expr_srfs(expr, depth)?;
                }
                for item in &mut update.returning {
                    self.rewrite_select_item_srfs(item, depth)?;
                }
                Ok(())
            }
            Statement::Delete(delete) => {
                if let Some(with) = &mut delete.with {
                    self.rewrite_with_srfs(with, depth)?;
                }
                for item in &mut delete.using {
                    self.rewrite_from_item_srfs(item, depth)?;
                }
                if let Some(expr) = &mut delete.selection {
                    self.rewrite_expr_srfs(expr, depth)?;
                }
                for item in &mut delete.returning {
                    self.rewrite_select_item_srfs(item, depth)?;
                }
                Ok(())
            }
            Statement::Merge(merge) => {
                if let Some(with) = &mut merge.with {
                    self.rewrite_with_srfs(with, depth)?;
                }
                self.rewrite_from_relation_srfs(&mut merge.source, depth)?;
                self.rewrite_expr_srfs(&mut merge.on, depth)?;
                for when in &mut merge.whens {
                    if let Some(condition) = &mut when.condition {
                        self.rewrite_expr_srfs(condition, depth)?;
                    }
                    match &mut when.action {
                        MergeAction::Update { assignments } => {
                            for assignment in assignments {
                                self.rewrite_assignment_srfs(assignment, depth)?;
                            }
                        }
                        MergeAction::Insert { values, .. } => {
                            for value in values {
                                self.rewrite_expr_srfs(value, depth)?;
                            }
                        }
                        MergeAction::Delete | MergeAction::DoNothing => {}
                    }
                }
                for item in &mut merge.returning {
                    self.rewrite_select_item_srfs(item, depth)?;
                }
                Ok(())
            }
            Statement::Explain(explain) => {
                self.rewrite_statement_srfs(&mut explain.statement, depth)
            }
            Statement::Call(call) => {
                for argument in &mut call.args {
                    self.rewrite_expr_srfs(argument, depth)?;
                }
                Ok(())
            }
            Statement::CreateTableAs(create) => {
                self.rewrite_select_srfs(&mut create.query, depth)
            }
            Statement::CreateView(create) => self.rewrite_select_srfs(&mut create.query, depth),
            Statement::CreateMaterializedView(create) => {
                self.rewrite_select_srfs(&mut create.query, depth)
            }
            _ => Ok(()),
        }
    }

    fn rewrite_with_srfs(&mut self, with: &mut WithClause, depth: usize) -> Result<(), DbError> {
        for cte in &mut with.ctes {
            self.rewrite_statement_srfs(&mut cte.query, depth)?;
        }
        Ok(())
    }

    fn rewrite_assignment_srfs(
        &mut self,
        assignment: &mut rusty_sql::ast::Assignment,
        depth: usize,
    ) -> Result<(), DbError> {
        for subscript in &mut assignment.subscripts {
            if let Some(lower) = &mut subscript.lower {
                self.rewrite_expr_srfs(lower, depth)?;
            }
            if let Some(upper) = &mut subscript.upper {
                self.rewrite_expr_srfs(upper, depth)?;
            }
        }
        self.rewrite_expr_srfs(&mut assignment.value, depth)
    }

    fn rewrite_select_item_srfs(
        &mut self,
        item: &mut SelectItem,
        depth: usize,
    ) -> Result<(), DbError> {
        if let SelectItemKind::Expr(expr) = &mut item.kind {
            self.rewrite_expr_srfs(expr, depth)?;
        }
        Ok(())
    }

    fn rewrite_select_srfs(
        &mut self,
        select: &mut SelectStmt,
        depth: usize,
    ) -> Result<(), DbError> {
        if let Some(with) = &mut select.with {
            self.rewrite_with_srfs(with, depth)?;
        }
        self.rewrite_body_srfs(&mut select.body, depth)?;
        for item in &mut select.order_by {
            self.rewrite_expr_srfs(&mut item.expr, depth)?;
        }
        if let Some(expr) = &mut select.limit {
            self.rewrite_expr_srfs(expr, depth)?;
        }
        if let Some(expr) = &mut select.offset {
            self.rewrite_expr_srfs(expr, depth)?;
        }
        if let Some(fetch) = &mut select.fetch
            && let Some(count) = &mut fetch.count
        {
            self.rewrite_expr_srfs(count, depth)?;
        }
        Ok(())
    }

    fn rewrite_body_srfs(&mut self, body: &mut SelectBody, depth: usize) -> Result<(), DbError> {
        match body {
            SelectBody::Simple(simple) => {
                if let Some(distinct) = &mut simple.distinct
                    && let Some(expressions) = &mut distinct.on
                {
                    for expr in expressions {
                        self.rewrite_expr_srfs(expr, depth)?;
                    }
                }
                for item in &mut simple.targets {
                    self.rewrite_select_item_srfs(item, depth)?;
                }
                for item in &mut simple.from {
                    self.rewrite_from_item_srfs(item, depth)?;
                }
                if let Some(expr) = &mut simple.selection {
                    self.rewrite_expr_srfs(expr, depth)?;
                }
                for item in &mut simple.group_by {
                    walk_group_by_mut(item, &mut |expr| {
                        self.rewrite_subquery_visit(expr, depth)
                    })?;
                }
                if let Some(expr) = &mut simple.having {
                    self.rewrite_expr_srfs(expr, depth)?;
                }
                for window in &mut simple.window {
                    walk_window_spec_mut(&mut window.spec, &mut |expr| {
                        self.rewrite_subquery_visit(expr, depth)
                    })?;
                }
                Ok(())
            }
            SelectBody::SetOp(operation) => {
                self.rewrite_body_srfs(&mut operation.left, depth)?;
                self.rewrite_body_srfs(&mut operation.right, depth)
            }
            SelectBody::Nested(select) => self.rewrite_select_srfs(select, depth),
            SelectBody::Values { rows, .. } => {
                for row in rows {
                    for expr in row {
                        self.rewrite_expr_srfs(expr, depth)?;
                    }
                }
                Ok(())
            }
        }
    }

    fn rewrite_from_item_srfs(
        &mut self,
        item: &mut FromItem,
        depth: usize,
    ) -> Result<(), DbError> {
        self.rewrite_from_relation_srfs(&mut item.relation, depth)?;
        for join in &mut item.joins {
            self.rewrite_from_relation_srfs(&mut join.relation, depth)?;
            if let JoinConstraint::On(expr) = &mut join.constraint {
                self.rewrite_expr_srfs(expr, depth)?;
            }
        }
        Ok(())
    }

    fn rewrite_from_relation_srfs(
        &mut self,
        relation: &mut FromRelation,
        depth: usize,
    ) -> Result<(), DbError> {
        match relation {
            FromRelation::Table { .. } => Ok(()),
            FromRelation::Subquery { query, .. } => self.rewrite_select_srfs(query, depth),
            FromRelation::Function {
                call,
                with_ordinality,
                lateral,
                alias,
            } => {
                let user_srf = match &call.kind {
                    ExprKind::Function(func_call) => match self.resolve_call(func_call)? {
                        Some((meta, filled))
                            if meta.returns_set || !meta.returns_table.is_empty() =>
                        {
                            Some((meta, filled))
                        }
                        _ => None,
                    },
                    _ => None,
                };
                let Some((meta, func_call)) = user_srf else {
                    return self.rewrite_expr_srfs(call, depth);
                };
                check_function_privilege(self.catalog, &self.effective_user, &meta.entry)?;
                if meta.language.eq_ignore_ascii_case("plpgsql") && self.options.is_none() {
                    // Leave PL/pgSQL set-returning functions untouched until the
                    // pass that has a runtime for them.
                    return Ok(());
                }
                if *with_ordinality {
                    return Err(DbError::feature_not_supported(
                        "WITH ORDINALITY on user-defined functions",
                    ));
                }
                if depth >= MAX_FUNCTION_DEPTH {
                    return Err(DbError::new("54001", "stack depth limit exceeded"));
                }
                let callee_user = self.callee_user(&meta);
                let mut query = self.with_effective_user(callee_user, |this| {
                    let query = this.expand_from_srf(&meta, &func_call)?;
                    if meta.language.eq_ignore_ascii_case("sql") {
                        crate::engine::check_table_privileges_for_user(
                            this.catalog,
                            &Statement::Select(query.clone()),
                            &this.effective_user,
                        )?;
                    }
                    Ok(query)
                })?;
                let span = call.span;
                let original_lateral = *lateral;
                let existing_alias = alias.clone();
                let uses_outer = func_call.args.iter().any(|argument| {
                    let param_count = self.options.as_ref().map_or(0, |o| o.params.len());
                    !is_constant_argument(argument.expr(), param_count)
                });
                let effective_alias = existing_alias.unwrap_or_else(|| Alias {
                    name: Ident {
                        value: meta.entry.name.clone(),
                        quoted: false,
                        span,
                    },
                    columns: Vec::new(),
                    column_types: Vec::new(),
                    span,
                });
                let callee_user = self.callee_user(&meta);
                self.with_effective_user(callee_user, |this| {
                    this.rewrite_select_srfs(&mut query, depth + 1)?;
                    walk_select_mut(&mut query, &mut |node| this.expand_node(node, depth + 1))
                })?;
                *relation = FromRelation::Subquery {
                    query: Box::new(query),
                    lateral: original_lateral || uses_outer,
                    alias: Some(effective_alias),
                };
                Ok(())
            }
            FromRelation::TableSample {
                relation,
                percent,
                repeatable,
                ..
            } => {
                self.rewrite_from_relation_srfs(relation, depth)?;
                self.rewrite_expr_srfs(percent, depth)?;
                if let Some(expr) = repeatable {
                    self.rewrite_expr_srfs(expr, depth)?;
                }
                Ok(())
            }
            FromRelation::RowsFrom { functions, .. } => {
                for call in functions {
                    self.rewrite_expr_srfs(call, depth)?;
                }
                Ok(())
            }
            FromRelation::Join { item, .. } => self.rewrite_from_item_srfs(item, depth),
        }
    }

    fn rewrite_expr_srfs(&mut self, expr: &mut Expr, depth: usize) -> Result<(), DbError> {
        walk_expr_mut(expr, &mut |node| self.rewrite_subquery_visit(node, depth))
    }

    fn rewrite_subquery_visit(&mut self, node: &mut Expr, depth: usize) -> Result<(), DbError> {
        match &mut node.kind {
            ExprKind::Subquery(select)
            | ExprKind::Exists(select)
            | ExprKind::ArraySubquery(select) => self.rewrite_select_srfs(select, depth),
            ExprKind::InSubquery { subquery, .. } => self.rewrite_select_srfs(subquery, depth),
            _ => Ok(()),
        }
    }

    fn expand_from_srf(
        &mut self,
        meta: &FunctionMeta,
        call: &FunctionCall,
    ) -> Result<SelectStmt, DbError> {
        if meta.language.eq_ignore_ascii_case("plpgsql") {
            return self.expand_plpgsql_from_srf(meta, call);
        }
        if !meta.language.eq_ignore_ascii_case("sql") {
            return Err(DbError::feature_not_supported(&format!(
                "functions in language \"{}\"",
                meta.language
            )));
        }
        if meta.entry.strict && !call.args.is_empty() && self.strict_srf_arguments_are_null(call)? {
            return self.plpgsql_srf_select(meta, &[]);
        }
        let body = meta.body.as_deref().unwrap_or(&meta.entry.source);
        let mut select = parse_sql_function_body(body)?;
        rewrite_current_user(&mut select, &self.effective_user);
        let args: Vec<Expr> = call
            .args
            .iter()
            .map(|argument| argument.expr().clone())
            .collect();
        substitute_parameters(&mut select, meta, &args)?;
        if !meta.returns_table.is_empty() {
            let names: Vec<String> = meta
                .returns_table
                .iter()
                .map(|(name, _)| name.clone())
                .collect();
            apply_srf_column_names(&mut select, &names, true)?;
        } else {
            apply_srf_column_names(&mut select, &[meta.entry.name.clone()], false)?;
        }
        if meta.entry.strict
            && let Some(condition) = strict_not_null_condition(&args, call.span)
        {
            apply_strict_filter(&mut select, &condition)?;
        }
        Ok(select)
    }

    /// Returns whether a STRICT set-returning function call has a constant
    /// argument that evaluates to SQL NULL, in which case the body must not
    /// run and the function produces zero rows.
    fn strict_srf_arguments_are_null(&self, call: &FunctionCall) -> Result<bool, DbError> {
        let param_count = self
            .options
            .as_ref()
            .map_or(0, |options| options.params.len());
        let state = self.options.as_ref().map(|options| {
            let mut state = SessionState::new(
                GucMap::with_defaults(),
                options.user.clone(),
                options.database.clone(),
                options.backend_pid,
                0,
            );
            state.params = options.params.clone();
            state
        });
        for argument in &call.args {
            let expr = argument.expr();
            if is_syntactic_null(expr) {
                return Ok(true);
            }
            if let Some(state) = &state
                && is_constant_argument(expr, param_count)
                && crate::exec::eval_expr(state, expr)?.datum.is_null()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Runs a PL/pgSQL set-returning function with constant arguments and
    /// materializes its rows as a subquery.
    fn expand_plpgsql_from_srf(
        &mut self,
        meta: &FunctionMeta,
        call: &FunctionCall,
    ) -> Result<SelectStmt, DbError> {
        let Some(options) = self.options.as_mut() else {
            return Err(DbError::feature_not_supported(
                "PL/pgSQL set-returning functions in FROM",
            ));
        };
        let effective_user = effective_user(self.catalog, &self.effective_user, meta);
        let rows = match &mut options.plpgsql {
            PlpgsqlAction::Describe => {
                return self.plpgsql_srf_select(meta, &[]);
            }
            PlpgsqlAction::Call(runner) => {
                let args = eval_plpgsql_arguments(
                    call,
                    &options.params,
                    &options.user,
                    &options.database,
                    options.backend_pid,
                    "PL/pgSQL set-returning functions with non-constant arguments are not supported",
                )?;
                if meta.entry.strict && args.iter().any(Datum::is_null) {
                    return self.plpgsql_srf_select(meta, &[]);
                }
                runner.call_set_function(meta, &args, &effective_user)?
            }
        };
        self.plpgsql_srf_select(meta, &rows)
    }

    /// Builds a `SELECT` producing the rows of a PL/pgSQL set-returning
    /// function, with declared column names and types.
    fn plpgsql_srf_select(
        &self,
        meta: &FunctionMeta,
        rows: &[Vec<Datum>],
    ) -> Result<SelectStmt, DbError> {
        use rusty_sql::ast::{Literal, SimpleSelect};
        let span = Span::default();
        let (names, types) = self.plpgsql_srf_columns(meta, rows);
        if rows.is_empty() {
            let targets: Vec<SelectItem> = names
                .iter()
                .zip(&types)
                .map(|(name, type_oid)| {
                    let null = Expr {
                        kind: ExprKind::Literal(Literal::Null),
                        span,
                    };
                    SelectItem {
                        kind: SelectItemKind::Expr(self.cast_to_oid(null, *type_oid)),
                        alias: Some(Ident {
                            value: name.clone(),
                            quoted: false,
                            span,
                        }),
                        span,
                    }
                })
                .collect();
            return Ok(SelectStmt {
                with: None,
                body: SelectBody::Simple(Box::new(SimpleSelect {
                    distinct: None,
                    targets,
                    into: None,
                    from: Vec::new(),
                    selection: Some(Expr {
                        kind: ExprKind::Literal(Literal::Boolean(false)),
                        span,
                    }),
                    group_by: Vec::new(),
                    having: None,
                    window: Vec::new(),
                    span,
                })),
                order_by: Vec::new(),
                limit: None,
                offset: None,
                fetch: None,
                locking: Vec::new(),
                span,
            });
        }
        let value_rows: Vec<Vec<Expr>> = rows
            .iter()
            .map(|row| {
                row.iter()
                    .enumerate()
                    .map(|(index, value)| {
                        let type_oid = types.get(index).copied().unwrap_or(oid::OID_INVALID);
                        self.cast_to_oid(datum_expr(value), type_oid)
                    })
                    .collect()
            })
            .collect();
        let mut select = SelectStmt {
            with: None,
            body: SelectBody::Values {
                rows: value_rows,
                span,
            },
            order_by: Vec::new(),
            limit: None,
            offset: None,
            fetch: None,
            locking: Vec::new(),
            span,
        };
        apply_srf_column_names(&mut select, &names, true)?;
        Ok(select)
    }

    /// Determines the column names and type OIDs of a PL/pgSQL set-returning
    /// function from its declaration and emitted rows.
    fn plpgsql_srf_columns(
        &self,
        meta: &FunctionMeta,
        rows: &[Vec<Datum>],
    ) -> (Vec<String>, Vec<u32>) {
        let row_width = rows.iter().map(Vec::len).max().unwrap_or(0);
        let return_oid = meta.entry.return_type.value();
        let infer_type = |index: usize| {
            rows.iter()
                .filter_map(|row| row.get(index))
                .find(|value| !value.is_null())
                .map(Datum::type_oid)
                .filter(|type_oid| *type_oid != oid::OID_INVALID)
                .unwrap_or(oid::OID_TEXT)
        };
        if !meta.returns_table.is_empty() {
            let width = meta.returns_table.len().max(row_width);
            let mut names = Vec::with_capacity(width);
            let mut types = Vec::with_capacity(width);
            for index in 0..width {
                if let Some((name, type_oid)) = meta.returns_table.get(index) {
                    names.push(name.clone());
                    types.push(*type_oid);
                } else {
                    names.push(format!("column{}", index + 1));
                    types.push(infer_type(index));
                }
            }
            return (names, types);
        }
        let width = row_width.max(1);
        if width == 1 && return_oid != oid::OID_INVALID && return_oid != OID_RECORD {
            return (vec![meta.entry.name.clone()], vec![return_oid]);
        }
        let names = if width == 1 {
            vec![meta.entry.name.clone()]
        } else {
            (1..=width).map(|index| format!("column{index}")).collect()
        };
        let types = (0..width).map(infer_type).collect();
        (names, types)
    }

    /// Casts `expr` to the named type of `type_oid`, if the type is known.
    fn cast_to_oid(&self, expr: Expr, type_oid: u32) -> Expr {
        if type_oid == oid::OID_INVALID || type_oid == OID_RECORD {
            return expr;
        }
        let name = self
            .catalog
            .type_name(rusty_catalog::Oid::new(type_oid))
            .or_else(|| {
                let name = rusty_funcs::type_name(type_oid);
                (!name.eq_ignore_ascii_case("unknown")).then(|| name.to_owned())
            });
        let Some(name) = name else {
            return expr;
        };
        if name.eq_ignore_ascii_case("unknown") || name.eq_ignore_ascii_case("record") {
            return expr;
        }
        let span = expr.span;
        let words: Vec<String> = name.split_whitespace().map(str::to_owned).collect();
        if words.is_empty() {
            return expr;
        }
        Expr {
            kind: ExprKind::Cast {
                expr: Box::new(expr),
                type_name: TypeName {
                    words,
                    modifiers: Vec::new(),
                    array_dims: Vec::new(),
                    span,
                },
            },
            span,
        }
    }

    /// Returns whether `expr` is known to be SQL NULL without executing the
    /// query: a NULL literal, a cast or parentheses around one, or a bound
    /// parameter whose value is NULL.
    fn is_known_null_argument(&self, expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Literal(Literal::Null) => true,
            ExprKind::Cast { expr: inner, .. } | ExprKind::Nested(inner) => {
                self.is_known_null_argument(inner)
            }
            ExprKind::Parameter(index) => {
                let position = usize::try_from(*index)
                    .ok()
                    .and_then(|value| value.checked_sub(1));
                self.options
                    .as_ref()
                    .and_then(|options| position.and_then(|pos| options.params.get(pos)))
                    .is_some_and(Datum::is_null)
            }
            _ => false,
        }
    }

    fn expand_call(
        &mut self,
        call: &FunctionCall,
        meta: &FunctionMeta,
        depth: usize,
    ) -> Result<ExprKind, DbError> {
        if meta.language.eq_ignore_ascii_case("plpgsql") {
            return self.expand_plpgsql_call(call, meta);
        }
        if !meta.language.eq_ignore_ascii_case("sql") {
            return Err(DbError::feature_not_supported(&format!(
                "functions in language \"{}\"",
                meta.language
            )));
        }
        let body = meta.body.as_deref().unwrap_or(&meta.entry.source);
        let mut select = parse_sql_function_body(body)?;
        let callee_user = self.callee_user(meta);
        rewrite_current_user(&mut select, &callee_user);
        let args: Vec<Expr> = call
            .args
            .iter()
            .map(|argument| argument.expr().clone())
            .collect();
        if meta.entry.strict
            && args
                .iter()
                .any(|argument| self.is_known_null_argument(argument))
        {
            return Ok(cast_result(
                ExprKind::Literal(Literal::Null),
                call.span,
                meta,
            ));
        }
        substitute_parameters(&mut select, meta, &args)?;
        crate::engine::check_table_privileges_for_user(
            self.catalog,
            &Statement::Select(select.clone()),
            &callee_user,
        )?;
        let kind = self.with_effective_user(callee_user, |this| {
            if let Some(mut expression) = simple_select_expression(&select) {
                this.expand_expression(&mut expression, depth + 1)?;
                Ok(expression.kind)
            } else {
                expand_select(&mut select, this, depth + 1)?;
                Ok(ExprKind::Subquery(Box::new(select)))
            }
        })?;
        let kind = if meta.entry.strict && !args.is_empty() {
            strict_case(&args, kind, call.span, meta)
        } else {
            kind
        };
        Ok(cast_result(kind, call.span, meta))
    }

    fn expand_plpgsql_call(
        &mut self,
        call: &FunctionCall,
        meta: &FunctionMeta,
    ) -> Result<ExprKind, DbError> {
        let Some(options) = self.options.as_mut() else {
            return Ok(ExprKind::Function(call.clone()));
        };
        match &mut options.plpgsql {
            PlpgsqlAction::Describe => {
                let kind = ExprKind::Literal(rusty_sql::ast::Literal::Null);
                Ok(cast_result(kind, call.span, meta))
            }
            PlpgsqlAction::Call(runner) => {
                if call
                    .args
                    .iter()
                    .any(|argument| !is_constant_argument(argument.expr(), options.params.len()))
                {
                    // Leave calls with column or expression arguments in the
                    // statement so the executor evaluates them once per row.
                    return Ok(ExprKind::Function(call.clone()));
                }
                let args = eval_plpgsql_arguments(
                    call,
                    &options.params,
                    &options.user,
                    &options.database,
                    options.backend_pid,
                    "PL/pgSQL functions with non-constant arguments are not supported",
                )?;
                if meta.entry.strict && args.iter().any(Datum::is_null) {
                    let kind = ExprKind::Literal(Literal::Null);
                    return Ok(cast_result(kind, call.span, meta));
                }
                let effective_user = effective_user(self.catalog, &self.effective_user, meta);
                let value = runner.call_function(meta, &args, &effective_user)?;
                let kind = datum_expr(&value).kind;
                Ok(cast_result(kind, call.span, meta))
            }
        }
    }

    fn expand_expression(&mut self, expr: &mut Expr, depth: usize) -> Result<(), DbError> {
        walk_expr_mut(expr, &mut |node| self.expand_node(node, depth))
    }
}

fn expand_select(select: &mut SelectStmt, expander: &mut Expander<'_, '_>, depth: usize) -> Result<(), DbError> {
    walk_select_mut(select, &mut |node| expander.expand_node(node, depth))
}

/// Evaluates the arguments of a PL/pgSQL function call, rejecting arguments
/// that reference table columns.
fn eval_plpgsql_arguments(
    call: &FunctionCall,
    params: &[Datum],
    user: &str,
    database: &str,
    backend_pid: i32,
    non_constant_message: &str,
) -> Result<Vec<Datum>, DbError> {
    let mut state = SessionState::new(
        GucMap::with_defaults(),
        user.to_owned(),
        database.to_owned(),
        backend_pid,
        0,
    );
    state.params = params.to_vec();
    let mut values = Vec::with_capacity(call.args.len());
    for argument in &call.args {
        let expr = argument.expr();
        if !is_constant_argument(expr, state.params.len()) {
            return Err(DbError::new(
                sqlstate::FEATURE_NOT_SUPPORTED,
                non_constant_message,
            ));
        }
        values.push(crate::exec::eval_expr(&state, expr)?.datum);
    }
    Ok(values)
}

/// Returns whether `expr` can be evaluated without a table row.
fn is_constant_argument(expr: &Expr, param_count: usize) -> bool {
    let mut probe = expr.clone();
    let mut constant = true;
    let _ = walk_expr_mut(&mut probe, &mut |node| {
        match &node.kind {
            ExprKind::ColumnRef(reference) => {
                let is_pseudo_column = reference.parts.len() == 1
                    && matches!(
                        reference.parts[0].value.as_str(),
                        "current_user"
                            | "session_user"
                            | "user"
                            | "current_database"
                            | "current_catalog"
                            | "current_schema"
                    );
                if !is_pseudo_column {
                    constant = false;
                }
            }
            ExprKind::Parameter(index) => {
                if *index == 0 || usize::try_from(*index).map_or(true, |i| i > param_count) {
                    constant = false;
                }
            }
            ExprKind::Subquery(_)
            | ExprKind::Exists(_)
            | ExprKind::ArraySubquery(_)
            | ExprKind::InSubquery { .. }
            | ExprKind::Default
            | ExprKind::Error => constant = false,
            _ => {}
        }
        Ok(())
    });
    constant
}

/// Builds a literal expression for a datum.
fn datum_expr(value: &Datum) -> Expr {
    use rusty_sql::ast::Literal;
    let literal = match value {
        Datum::Null => Literal::Null,
        Datum::Bool(flag) => Literal::Boolean(*flag),
        Datum::Int2(number) => Literal::Number(number.to_string()),
        Datum::Int4(number) => Literal::Number(number.to_string()),
        Datum::Int8(number) => Literal::Number(number.to_string()),
        Datum::Oid(number) => Literal::Number(number.to_string()),
        Datum::Float4(number) => Literal::Number(number.to_string()),
        Datum::Float8(number) => Literal::Number(number.to_string()),
        Datum::Numeric(number) => Literal::Number(number.to_string()),
        Datum::Text(text) => Literal::String(text.clone()),
        other => Literal::String(other.to_string()),
    };
    Expr {
        kind: ExprKind::Literal(literal),
        span: Span::default(),
    }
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

/// Returns whether `expr` is a `NULL` literal, possibly wrapped in casts or
/// parentheses.
fn is_syntactic_null(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Literal(Literal::Null) => true,
        ExprKind::Cast { expr: inner, .. } | ExprKind::Nested(inner) => is_syntactic_null(inner),
        _ => false,
    }
}

/// Builds a condition that is true when any of `args` is SQL NULL.
fn any_argument_is_null(args: &[Expr], span: Span) -> Option<Expr> {
    let mut condition: Option<Expr> = None;
    for arg in args {
        let is_null = Expr {
            kind: ExprKind::IsNull {
                expr: Box::new(arg.clone()),
                negated: false,
            },
            span,
        };
        condition = Some(match condition {
            None => is_null,
            Some(existing) => Expr {
                kind: ExprKind::Binary {
                    op: BinaryOp::Or,
                    left: Box::new(existing),
                    right: Box::new(is_null),
                },
                span,
            },
        });
    }
    condition
}

/// Builds a condition that is true when all of `args` are non-NULL.
fn strict_not_null_condition(args: &[Expr], span: Span) -> Option<Expr> {
    let mut condition: Option<Expr> = None;
    for arg in args {
        let not_null = Expr {
            kind: ExprKind::IsNull {
                expr: Box::new(arg.clone()),
                negated: true,
            },
            span,
        };
        condition = Some(match condition {
            None => not_null,
            Some(existing) => Expr {
                kind: ExprKind::Binary {
                    op: BinaryOp::And,
                    left: Box::new(existing),
                    right: Box::new(not_null),
                },
                span,
            },
        });
    }
    condition
}

/// Wraps `body` in `CASE WHEN any argument IS NULL THEN NULL ELSE body END`,
/// so a STRICT SQL function does not evaluate its body for NULL arguments.
fn strict_case(args: &[Expr], body: ExprKind, span: Span, meta: &FunctionMeta) -> ExprKind {
    let Some(condition) = any_argument_is_null(args, span) else {
        return body;
    };
    let null_result = Expr {
        kind: cast_result(ExprKind::Literal(Literal::Null), span, meta),
        span,
    };
    ExprKind::Case(CaseExpr {
        operand: None,
        whens: vec![WhenClause {
            condition,
            result: null_result,
            span,
        }],
        else_result: Some(Box::new(Expr { kind: body, span })),
    })
}

/// Adds `condition` to the WHERE clause of every simple branch of `select`.
fn apply_strict_filter(select: &mut SelectStmt, condition: &Expr) -> Result<(), DbError> {
    let span = select.span;
    apply_strict_filter_to_body(&mut select.body, condition, span)
}

fn apply_strict_filter_to_body(
    body: &mut SelectBody,
    condition: &Expr,
    span: Span,
) -> Result<(), DbError> {
    match body {
        SelectBody::Simple(simple) => {
            let selection = match simple.selection.take() {
                None => condition.clone(),
                Some(existing) => Expr {
                    kind: ExprKind::Binary {
                        op: BinaryOp::And,
                        left: Box::new(existing),
                        right: Box::new(condition.clone()),
                    },
                    span,
                },
            };
            simple.selection = Some(selection);
            Ok(())
        }
        SelectBody::SetOp(operation) => {
            apply_strict_filter_to_body(&mut operation.left, condition, span)?;
            apply_strict_filter_to_body(&mut operation.right, condition, span)
        }
        SelectBody::Nested(select) => {
            apply_strict_filter_to_body(&mut select.body, condition, span)
        }
        SelectBody::Values { .. } => Ok(()),
    }
}

fn parse_default_expression(sql: &str) -> Result<Expr, DbError> {
    let statements = rusty_sql::parse_sql(&format!("SELECT {sql}")).map_err(|error| {
        DbError::new(
            sqlstate::SYNTAX_ERROR,
            format!("{} at or near \"{}\"", error.message, error.near),
        )
    })?;
    for statement in statements {
        if let Statement::Select(select) = statement
            && let SelectBody::Simple(simple) = select.body
            && let Some(item) = simple.targets.into_iter().next()
        {
            match item.kind {
                SelectItemKind::Expr(expr) => return Ok(expr),
                SelectItemKind::Wildcard { .. } => break,
            }
        }
    }
    Err(DbError::new(
        sqlstate::INTERNAL_ERROR,
        "invalid stored function default expression",
    ))
}

/// Replaces references to the current role in an inlined SQL function body
/// with `role`, so `current_user` reflects the function's effective role even
/// though the body executes inside the caller's statement.
fn rewrite_current_user(select: &mut SelectStmt, role: &str) {
    let _ = walk_select_mut(select, &mut |expr| {
        let replace = match &expr.kind {
            ExprKind::ColumnRef(reference) => {
                reference.parts.len() == 1
                    && !reference.parts[0].quoted
                    && matches!(reference.parts[0].value.as_str(), "current_user" | "user")
            }
            ExprKind::Function(call) => {
                call.name.parts.len() == 1
                    && !call.name.parts[0].quoted
                    && call.args.is_empty()
                    && matches!(call.name.parts[0].value.as_str(), "current_user" | "user")
            }
            _ => false,
        };
        if replace {
            expr.kind = ExprKind::Literal(Literal::String(role.to_owned()));
        }
        Ok(())
    });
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

/// Substitutes function parameter references in any statement, used by SQL
/// procedures called through `CALL` with arguments.
pub(crate) fn substitute_statement_parameters(
    statement: &mut Statement,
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
    walk_statement_mut(statement, &mut |expr| {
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

/// Replaces `$n` parameter references with literal values, used by the SPI
/// execution of PL/pgSQL statements whose parameters are already bound.
pub(crate) fn substitute_parameter_datums(
    statement: &mut Statement,
    params: &[Datum],
) -> Result<(), DbError> {
    walk_statement_mut(statement, &mut |expr| {
        if let ExprKind::Parameter(index) = &expr.kind {
            let position = usize::try_from(*index)
                .ok()
                .and_then(|value| value.checked_sub(1));
            if let Some(datum) = position.and_then(|position| params.get(position)) {
                expr.kind = datum_expr(datum).kind;
            }
        }
        Ok(())
    })
}

/// Applies the output column names of a set-returning function to its body.
fn apply_srf_column_names(
    select: &mut SelectStmt,
    names: &[String],
    overwrite: bool,
) -> Result<(), DbError> {
    apply_srf_column_names_to_body(&mut select.body, names, overwrite)
}

fn apply_srf_column_names_to_body(
    body: &mut SelectBody,
    names: &[String],
    overwrite: bool,
) -> Result<(), DbError> {
    match body {
        SelectBody::Simple(simple) => {
            for (index, item) in simple.targets.iter_mut().enumerate() {
                let Some(name) = names.get(index) else {
                    break;
                };
                if matches!(item.kind, SelectItemKind::Wildcard { .. }) {
                    continue;
                }
                if overwrite || item.alias.is_none() {
                    item.alias = Some(Ident {
                        value: name.clone(),
                        quoted: false,
                        span: item.span,
                    });
                }
            }
            Ok(())
        }
        SelectBody::SetOp(operation) => {
            apply_srf_column_names_to_body(&mut operation.left, names, overwrite)?;
            apply_srf_column_names_to_body(&mut operation.right, names, overwrite)
        }
        SelectBody::Nested(select) => apply_srf_column_names_to_body(&mut select.body, names, overwrite),
        SelectBody::Values { rows, span } => {
            let span = *span;
            let rows = std::mem::take(rows);
            let inner = SelectStmt {
                with: None,
                body: SelectBody::Values { rows, span },
                order_by: Vec::new(),
                limit: None,
                offset: None,
                fetch: None,
                locking: Vec::new(),
                span,
            };
            let alias_ident = Ident {
                value: "_rusty_srf_values".to_owned(),
                quoted: false,
                span,
            };
            let mut targets = Vec::with_capacity(names.len());
            for (index, name) in names.iter().enumerate() {
                targets.push(SelectItem {
                    kind: SelectItemKind::Expr(Expr {
                        kind: ExprKind::ColumnRef(ColumnRef {
                            parts: vec![
                                alias_ident.clone(),
                                Ident {
                                    value: format!("column{}", index + 1),
                                    quoted: false,
                                    span,
                                },
                            ],
                        }),
                        span,
                    }),
                    alias: Some(Ident {
                        value: name.clone(),
                        quoted: false,
                        span,
                    }),
                    span,
                });
            }
            *body = SelectBody::Simple(Box::new(rusty_sql::ast::SimpleSelect {
                distinct: None,
                targets,
                into: None,
                from: vec![FromItem {
                    relation: FromRelation::Subquery {
                        query: Box::new(inner),
                        lateral: false,
                        alias: Some(Alias {
                            name: alias_ident,
                            columns: Vec::new(),
                            column_types: Vec::new(),
                            span,
                        }),
                    },
                    joins: Vec::new(),
                    span,
                }],
                selection: None,
                group_by: Vec::new(),
                having: None,
                window: Vec::new(),
                span,
            }));
            Ok(())
        }
    }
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

pub(crate) fn walk_expr_mut<F>(expr: &mut Expr, visit: &mut F) -> Result<(), DbError>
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
        | ExprKind::IsJson { expr: inner, .. }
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
                walk_expr_mut(argument.expr_mut(), visit)?;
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
