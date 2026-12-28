//! DML through views: automatic rewriting to the base table and `INSTEAD OF`
//! row triggers.
//!
//! A view that selects from a single base table with a plain target list and
//! no `DISTINCT`/`GROUP BY`/`HAVING`/`LIMIT`/set operations is automatically
//! updatable: `INSERT`, `UPDATE` and `DELETE` are rewritten to target the base
//! relation and the view's column mapping and `WHERE` clause are folded into
//! the statement. A view with an `INSTEAD OF` trigger for the operation fires
//! that trigger for each affected row instead, taking precedence over the
//! automatic rewrite.
//!
//! Views that are neither auto-updatable nor covered by an `INSTEAD OF`
//! trigger are rejected with `55000`, matching PostgreSQL's diagnostics.

use super::*;
use crate::ddl::{TriggerMeta, ViewMeta};
use crate::dispatch::{QueryResult, field_description};
use crate::error::DbError;
use rusty_sql::ast::{
    Alias, AnyAllRight, BinaryOp, ColumnRef, DeleteStmt, FromItem, FromRelation, FunctionArg,
    Ident, InsertStmt, Literal, SelectItem, SelectItemKind, SimpleSelect, UpdateStmt,
};
use rusty_sql::Span;

/// Result of handling a DML statement aimed at a view.
pub(super) enum ViewDmlOutcome {
    /// The statement was rewritten to target the base relation.
    Rewritten(Statement),
    /// The statement was handled by `INSTEAD OF` triggers.
    Executed(QueryResult),
}

/// Column mapping of one automatically updatable view.
struct ViewDmlInfo {
    /// The view relation.
    view: Relation,
    /// The single base relation of the view.
    base: Relation,
    /// Visible column names of the view, in output order.
    view_columns: Vec<String>,
    /// For each view column, the base column it selects, if it is a plain
    /// column reference.
    base_column_map: Vec<Option<String>>,
    /// For each view column, the target expression when it is not a plain
    /// column reference.
    expression_map: Vec<Option<Expr>>,
    /// The view's own `WHERE` predicate, in terms of the base relation.
    view_where: Option<Expr>,
    /// Names used to qualify the base relation inside the view definition.
    base_qualifiers: Vec<String>,
}

impl EngineInner {
    /// Handles DML whose target relation is a view.
    ///
    /// Returns `None` when the statement does not target a view.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_view_dml(
        &mut self,
        statement: &Statement,
        params: &[Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        session_id: i32,
        access_method: &str,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<Option<ViewDmlOutcome>, DbError> {
        let (table, event) = match statement {
            Statement::Insert(insert) => (&insert.table, "INSERT"),
            Statement::Update(update) => (&update.table, "UPDATE"),
            Statement::Delete(delete) => (&delete.table, "DELETE"),
            _ => return Ok(None),
        };
        let relation = match self.resolve_relation(table) {
            Ok(relation) => relation.clone(),
            Err(_) => return Ok(None),
        };
        if relation.relkind == RelKind::MaterializedView {
            return Err(DbError::new(
                "42809",
                format!("cannot change materialized view \"{}\"", relation.name),
            ));
        }
        if relation.relkind != RelKind::View {
            return Ok(None);
        }
        let Some(meta) = self.ddl.views.get(&relation.oid.value()).cloned() else {
            return Ok(None);
        };
        if meta.materialized {
            return Err(DbError::new(
                "42809",
                format!("cannot change materialized view \"{}\"", relation.name),
            ));
        }
        let triggers = self.matching_row_triggers(relation.oid.value(), "INSTEAD OF", event);
        if !triggers.is_empty() {
            let result = match statement {
                Statement::Insert(insert) => self.execute_instead_of_insert(
                    insert,
                    &relation,
                    &triggers,
                    params,
                    snapshot,
                    xid,
                    command_id,
                    batch_size,
                    session_id,
                    access_method,
                    user,
                    database,
                    command_counter,
                )?,
                Statement::Update(update) => self.execute_instead_of_update(
                    update,
                    &relation,
                    &triggers,
                    params,
                    snapshot,
                    xid,
                    command_id,
                    batch_size,
                    session_id,
                    access_method,
                    user,
                    database,
                    command_counter,
                )?,
                Statement::Delete(delete) => self.execute_instead_of_delete(
                    delete,
                    &relation,
                    &triggers,
                    params,
                    snapshot,
                    xid,
                    command_id,
                    batch_size,
                    session_id,
                    access_method,
                    user,
                    database,
                    command_counter,
                )?,
                _ => unreachable!("only DML reaches view handling"),
            };
            return Ok(Some(ViewDmlOutcome::Executed(result)));
        }
        let Some(info) = self.analyze_view_dml(&relation, &meta)? else {
            return Err(non_updatable_view_error(&relation.name, event));
        };
        let rewritten = self.rewrite_auto_view_dml(statement, &info)?;
        Ok(Some(ViewDmlOutcome::Rewritten(rewritten)))
    }

    /// Parses a view definition and derives its base table and column
    /// mapping, or returns `None` when the view is not automatically
    /// updatable.
    fn analyze_view_dml(
        &self,
        view: &Relation,
        meta: &ViewMeta,
    ) -> Result<Option<ViewDmlInfo>, DbError> {
        let statements = rusty_sql::parse_sql(&meta.query).map_err(|error| {
            DbError::new(
                sqlstate::INTERNAL_ERROR,
                format!("stored view definition is invalid: {}", error.message),
            )
        })?;
        let Some(Statement::Select(select)) = statements.into_iter().next() else {
            return Err(DbError::new(
                sqlstate::INTERNAL_ERROR,
                "stored view definition is not a SELECT",
            ));
        };
        if select.with.is_some()
            || select.limit.is_some()
            || select.offset.is_some()
            || select.fetch.is_some()
        {
            return Ok(None);
        }
        let SelectBody::Simple(simple) = &select.body else {
            return Ok(None);
        };
        if simple.into.is_some()
            || simple.distinct.is_some()
            || !simple.group_by.is_empty()
            || simple.having.is_some()
            || !simple.window.is_empty()
        {
            return Ok(None);
        }
        if simple.from.len() != 1 || !simple.from[0].joins.is_empty() {
            return Ok(None);
        }
        let FromRelation::Table {
            name: base_name,
            alias: base_alias,
            ..
        } = &simple.from[0].relation
        else {
            return Ok(None);
        };
        let base = match self.resolve_relation(base_name) {
            Ok(base) => base.clone(),
            Err(_) => return Ok(None),
        };
        if !matches!(base.relkind, RelKind::Table | RelKind::PartitionedTable) {
            return Ok(None);
        }
        let base_columns: Vec<String> = base
            .visible_attributes()
            .map(|attribute| attribute.name.clone())
            .collect();
        let view_columns: Vec<String> = view
            .visible_attributes()
            .map(|attribute| attribute.name.clone())
            .collect();
        let mut base_column_map: Vec<Option<String>> = Vec::new();
        let mut expression_map: Vec<Option<Expr>> = Vec::new();
        for item in &simple.targets {
            match &item.kind {
                SelectItemKind::Wildcard { .. } => {
                    for column in &base_columns {
                        base_column_map.push(Some(column.clone()));
                        expression_map.push(None);
                    }
                }
                SelectItemKind::Expr(expr) => {
                    if expr_contains_aggregate_or_window(expr) {
                        return Ok(None);
                    }
                    if let ExprKind::ColumnRef(reference) = &expr.kind {
                        let column = reference
                            .parts
                            .last()
                            .map(|ident| ident.value.clone())
                            .unwrap_or_default();
                        if base_columns.iter().any(|candidate| *candidate == column) {
                            base_column_map.push(Some(column));
                        } else {
                            base_column_map.push(None);
                        }
                        expression_map.push(None);
                    } else if matches!(expr.kind, ExprKind::Default) {
                        base_column_map.push(None);
                        expression_map.push(None);
                    } else {
                        base_column_map.push(None);
                        expression_map.push(Some(expr.clone()));
                    }
                }
            }
        }
        if base_column_map.len() != view_columns.len()
            || base_column_map.iter().all(Option::is_none)
        {
            return Ok(None);
        }
        let base_qualifiers = match base_alias {
            Some(alias) => vec![alias.name.value.clone()],
            None => vec![base.name.clone()],
        };
        Ok(Some(ViewDmlInfo {
            view: view.clone(),
            base,
            view_columns,
            base_column_map,
            expression_map,
            view_where: simple.selection.clone(),
            base_qualifiers,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_instead_of_insert(
        &mut self,
        insert: &InsertStmt,
        view: &Relation,
        triggers: &[TriggerMeta],
        params: &[Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        session_id: i32,
        access_method: &str,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<QueryResult, DbError> {
        let names: Vec<String> = view
            .visible_attributes()
            .map(|attribute| attribute.name.clone())
            .collect();
        let types: Vec<u32> = view
            .visible_attributes()
            .map(|attribute| attribute.type_oid.value())
            .collect();
        let table_schema = self
            .catalog
            .namespace_by_oid(view.namespace)
            .map(|namespace| namespace.name.clone())
            .unwrap_or_else(|_| "public".to_owned());
        let target_indices: Vec<usize> = if insert.columns.is_empty() {
            (0..names.len()).collect()
        } else {
            let mut indices = Vec::with_capacity(insert.columns.len());
            for column in &insert.columns {
                let Some(index) = names.iter().position(|name| *name == column.value) else {
                    return Err(DbError::undefined_column(&column.value));
                };
                if indices.contains(&index) {
                    return Err(DbError::new(
                        "42701",
                        format!("column \"{}\" specified more than once", column.value),
                    ));
                }
                indices.push(index);
            }
            indices
        };
        let mut input_rows: Vec<Vec<Datum>> = Vec::new();
        match &insert.source {
            InsertSource::Values(rows) => {
                for row in rows {
                    if row.len() > target_indices.len() {
                        return Err(DbError::new(
                            sqlstate::SYNTAX_ERROR,
                            "INSERT has more expressions than target columns",
                        ));
                    }
                    if !insert.columns.is_empty() && row.len() < target_indices.len() {
                        return Err(DbError::new(
                            sqlstate::SYNTAX_ERROR,
                            "INSERT has more target columns than expressions",
                        ));
                    }
                    let evaluated = self.eval_insert_values(
                        row,
                        params,
                        snapshot,
                        xid,
                        command_id,
                        batch_size,
                        session_id,
                        user,
                    )?;
                    let mut fields = vec![Datum::Null; names.len()];
                    for (index, value) in target_indices.iter().zip(evaluated) {
                        let type_oid = types.get(*index).copied().unwrap_or(oid::OID_INVALID);
                        fields[*index] = self.coerce_to_column_type(value, type_oid)?;
                    }
                    input_rows.push(fields);
                }
            }
            InsertSource::Select(select) => {
                let rows = self.run_select_rows(
                    select,
                    params,
                    snapshot,
                    xid,
                    command_id,
                    batch_size,
                    session_id,
                    user,
                )?;
                for row in rows {
                    if row.len() > target_indices.len() {
                        return Err(DbError::new(
                            sqlstate::SYNTAX_ERROR,
                            "INSERT has more expressions than target columns",
                        ));
                    }
                    if !insert.columns.is_empty() && row.len() < target_indices.len() {
                        return Err(DbError::new(
                            sqlstate::SYNTAX_ERROR,
                            "INSERT has more target columns than expressions",
                        ));
                    }
                    let mut fields = vec![Datum::Null; names.len()];
                    for (index, value) in target_indices.iter().zip(row) {
                        let type_oid = types.get(*index).copied().unwrap_or(oid::OID_INVALID);
                        fields[*index] = self.coerce_to_column_type(value, type_oid)?;
                    }
                    input_rows.push(fields);
                }
            }
            InsertSource::DefaultValues => {
                input_rows.push(vec![Datum::Null; names.len()]);
            }
        }
        let mut count = 0u64;
        for fields in &input_rows {
            self.fire_row_triggers(
                view,
                &names,
                &table_schema,
                triggers,
                TriggerWhen::InsteadOf,
                TriggerOp::Insert,
                None,
                Some(fields),
                xid,
                batch_size,
                access_method,
                session_id,
                user,
                database,
                command_counter,
            )?;
            count += 1;
        }
        if insert.returning.is_empty() {
            return Ok(QueryResult::command(format!("INSERT 0 {count}")));
        }
        let (fields, rows) =
            project_view_returning(&insert.returning, &names, &types, &input_rows, user)?;
        Ok(QueryResult::new(fields, rows, format!("INSERT 0 {count}")))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_instead_of_update(
        &mut self,
        update: &UpdateStmt,
        view: &Relation,
        triggers: &[TriggerMeta],
        params: &[Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        session_id: i32,
        access_method: &str,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<QueryResult, DbError> {
        let names: Vec<String> = view
            .visible_attributes()
            .map(|attribute| attribute.name.clone())
            .collect();
        let types: Vec<u32> = view
            .visible_attributes()
            .map(|attribute| attribute.type_oid.value())
            .collect();
        let table_schema = self
            .catalog
            .namespace_by_oid(view.namespace)
            .map(|namespace| namespace.name.clone())
            .unwrap_or_else(|_| "public".to_owned());
        let mut targets = vec![SelectItem {
            kind: SelectItemKind::Wildcard { qualifier: None },
            alias: None,
            span: Span::default(),
        }];
        let mut assignment_indices = Vec::with_capacity(update.assignments.len());
        for (index, assignment) in update.assignments.iter().enumerate() {
            let column = assignment
                .target
                .last()
                .map(|ident| ident.value.clone())
                .unwrap_or_default();
            let Some(column_index) = names.iter().position(|name| *name == column) else {
                return Err(DbError::undefined_column(&column));
            };
            assignment_indices.push(column_index);
            let mut expression = assignment.value.clone();
            if matches!(expression.kind, ExprKind::Default) {
                expression.kind = ExprKind::Literal(Literal::Null);
            }
            targets.push(SelectItem {
                kind: SelectItemKind::Expr(expression),
                alias: Some(make_ident(&format!("__view_dml_new_{index}"))),
                span: Span::default(),
            });
        }
        let view_name = self.relation_object_name(view);
        let select = build_view_select(
            view_name,
            update.alias.clone(),
            targets,
            update.selection.clone(),
        );
        let rows = self.run_select_rows(
            &select,
            params,
            snapshot,
            xid,
            command_id,
            batch_size,
            session_id,
            user,
        )?;
        let mut count = 0u64;
        let mut new_rows: Vec<Vec<Datum>> = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() < names.len() + update.assignments.len() {
                return Err(DbError::new(
                    sqlstate::INTERNAL_ERROR,
                    "view scan returned too few columns",
                ));
            }
            let old = row[..names.len()].to_vec();
            let mut new = old.clone();
            for (index, column_index) in assignment_indices.iter().enumerate() {
                let value = row[names.len() + index].clone();
                let type_oid = types
                    .get(*column_index)
                    .copied()
                    .unwrap_or(oid::OID_INVALID);
                new[*column_index] = self.coerce_to_column_type(value, type_oid)?;
            }
            self.fire_row_triggers(
                view,
                &names,
                &table_schema,
                triggers,
                TriggerWhen::InsteadOf,
                TriggerOp::Update,
                Some(&old),
                Some(&new),
                xid,
                batch_size,
                access_method,
                session_id,
                user,
                database,
                command_counter,
            )?;
            count += 1;
            new_rows.push(new);
        }
        if update.returning.is_empty() {
            return Ok(QueryResult::command(format!("UPDATE {count}")));
        }
        let (fields, rows) =
            project_view_returning(&update.returning, &names, &types, &new_rows, user)?;
        Ok(QueryResult::new(fields, rows, format!("UPDATE {count}")))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_instead_of_delete(
        &mut self,
        delete: &DeleteStmt,
        view: &Relation,
        triggers: &[TriggerMeta],
        params: &[Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        session_id: i32,
        access_method: &str,
        user: &str,
        database: &str,
        command_counter: &mut u32,
    ) -> Result<QueryResult, DbError> {
        let names: Vec<String> = view
            .visible_attributes()
            .map(|attribute| attribute.name.clone())
            .collect();
        let types: Vec<u32> = view
            .visible_attributes()
            .map(|attribute| attribute.type_oid.value())
            .collect();
        let table_schema = self
            .catalog
            .namespace_by_oid(view.namespace)
            .map(|namespace| namespace.name.clone())
            .unwrap_or_else(|_| "public".to_owned());
        let view_name = self.relation_object_name(view);
        let select = build_view_select(
            view_name,
            delete.alias.clone(),
            vec![SelectItem {
                kind: SelectItemKind::Wildcard { qualifier: None },
                alias: None,
                span: Span::default(),
            }],
            delete.selection.clone(),
        );
        let rows = self.run_select_rows(
            &select,
            params,
            snapshot,
            xid,
            command_id,
            batch_size,
            session_id,
            user,
        )?;
        let mut count = 0u64;
        let mut old_rows: Vec<Vec<Datum>> = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() < names.len() {
                return Err(DbError::new(
                    sqlstate::INTERNAL_ERROR,
                    "view scan returned too few columns",
                ));
            }
            let old = row[..names.len()].to_vec();
            self.fire_row_triggers(
                view,
                &names,
                &table_schema,
                triggers,
                TriggerWhen::InsteadOf,
                TriggerOp::Delete,
                Some(&old),
                None,
                xid,
                batch_size,
                access_method,
                session_id,
                user,
                database,
                command_counter,
            )?;
            count += 1;
            old_rows.push(old);
        }
        if delete.returning.is_empty() {
            return Ok(QueryResult::command(format!("DELETE {count}")));
        }
        let (fields, rows) =
            project_view_returning(&delete.returning, &names, &types, &old_rows, user)?;
        Ok(QueryResult::new(fields, rows, format!("DELETE {count}")))
    }

    /// Plans and executes a SELECT, returning its rows as datums.
    #[allow(clippy::too_many_arguments)]
    fn run_select_rows(
        &mut self,
        select: &SelectStmt,
        params: &[Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        session_id: i32,
        user: &str,
    ) -> Result<Vec<Vec<Datum>>, DbError> {
        let statement = Statement::Select(select.clone());
        let statement = self.rewrite_sequence_statement(&statement, session_id)?;
        let plan = self.plan(&statement, session_id)?;
        let (batches, _) = self.execute_plan(
            &plan,
            params,
            snapshot,
            xid,
            command_id,
            batch_size,
            None,
            session_id,
            user,
        )?;
        Ok(batch_rows(&batches))
    }

    /// Evaluates one `VALUES` row of an `INSERT` through the planner and
    /// executor so constants, parameters, casts and functions all behave as
    /// they do in a SELECT.
    #[allow(clippy::too_many_arguments)]
    fn eval_insert_values(
        &mut self,
        row: &[Expr],
        params: &[Datum],
        snapshot: &Snapshot,
        xid: TransactionId,
        command_id: CommandId,
        batch_size: usize,
        session_id: i32,
        user: &str,
    ) -> Result<Vec<Datum>, DbError> {
        if row.is_empty() {
            return Ok(Vec::new());
        }
        let targets: Vec<SelectItem> = row
            .iter()
            .map(|expression| {
                let mut expression = expression.clone();
                if matches!(expression.kind, ExprKind::Default) {
                    expression.kind = ExprKind::Literal(Literal::Null);
                }
                SelectItem {
                    kind: SelectItemKind::Expr(expression),
                    alias: None,
                    span: Span::default(),
                }
            })
            .collect();
        let select = SelectStmt {
            with: None,
            body: SelectBody::Simple(Box::new(SimpleSelect {
                distinct: None,
                targets,
                into: None,
                from: Vec::new(),
                selection: None,
                group_by: Vec::new(),
                having: None,
                window: Vec::new(),
                span: Span::default(),
            })),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            fetch: None,
            locking: Vec::new(),
            span: Span::default(),
        };
        let rows = self.run_select_rows(
            &select,
            params,
            snapshot,
            xid,
            command_id,
            batch_size,
            session_id,
            user,
        )?;
        Ok(rows.into_iter().next().unwrap_or_default())
    }

    /// Casts a datum to the target column type when it is not already of that
    /// type.
    fn coerce_to_column_type(&self, value: Datum, type_oid: u32) -> Result<Datum, DbError> {
        if value.is_null() || type_oid == oid::OID_INVALID || value.type_oid() == type_oid {
            return Ok(value);
        }
        cast(&value, type_oid).map_err(|error| exec_error(ExecError::Function(error)))
    }

    /// Rewrites an auto-updatable view DML statement to target its base table.
    fn rewrite_auto_view_dml(
        &self,
        statement: &Statement,
        info: &ViewDmlInfo,
    ) -> Result<Statement, DbError> {
        match statement {
            Statement::Insert(insert) => {
                Ok(Statement::Insert(self.rewrite_auto_insert(insert, info)?))
            }
            Statement::Update(update) => {
                Ok(Statement::Update(self.rewrite_auto_update(update, info)?))
            }
            Statement::Delete(delete) => {
                Ok(Statement::Delete(self.rewrite_auto_delete(delete, info)?))
            }
            _ => Err(DbError::new(
                sqlstate::INTERNAL_ERROR,
                "unexpected statement for view DML rewrite",
            )),
        }
    }

    fn rewrite_auto_insert(
        &self,
        insert: &InsertStmt,
        info: &ViewDmlInfo,
    ) -> Result<InsertStmt, DbError> {
        let mut out = insert.clone();
        let mut columns = Vec::new();
        if insert.columns.is_empty() {
            for (index, view_column) in info.view_columns.iter().enumerate() {
                let Some(base) = info.base_column_map[index].as_ref() else {
                    return Err(cannot_insert_column_error(&info.view.name, view_column));
                };
                columns.push(make_ident(base));
            }
        } else {
            for column in &insert.columns {
                let Some(index) = info
                    .view_columns
                    .iter()
                    .position(|candidate| *candidate == column.value)
                else {
                    return Err(DbError::undefined_column(&column.value));
                };
                let Some(base) = info.base_column_map[index].as_ref() else {
                    return Err(cannot_insert_column_error(&info.view.name, &column.value));
                };
                columns.push(make_ident(base));
            }
        }
        out.table = self.relation_object_name(&info.base);
        out.columns = columns;
        let view_qualifiers = dml_source_qualifiers(&info.view, insert.alias.as_ref());
        let target_qualifier = target_qualifier(&info.base, insert.alias.as_ref());
        out.returning = rewrite_returning_items(
            &out.returning,
            info,
            &view_qualifiers,
            &target_qualifier,
        )?;
        Ok(out)
    }

    fn rewrite_auto_update(
        &self,
        update: &UpdateStmt,
        info: &ViewDmlInfo,
    ) -> Result<UpdateStmt, DbError> {
        let mut out = update.clone();
        let view_qualifiers = dml_source_qualifiers(&info.view, update.alias.as_ref());
        let target_qualifier = target_qualifier(&info.base, update.alias.as_ref());
        for assignment in &mut out.assignments {
            let column = assignment
                .target
                .last()
                .map(|ident| ident.value.clone())
                .unwrap_or_default();
            let Some(index) = info
                .view_columns
                .iter()
                .position(|candidate| *candidate == column)
            else {
                return Err(DbError::undefined_column(&column));
            };
            let Some(base) = info.base_column_map[index].as_ref() else {
                return Err(cannot_update_column_error(&info.view.name, &column));
            };
            assignment.target = vec![make_ident(base)];
            rewrite_expr_columns(
                &mut assignment.value,
                Some(&info.base_column_map),
                &info.view_columns,
                &view_qualifiers,
                &target_qualifier,
            );
        }
        let mut user_where = update.selection.clone();
        if let Some(selection) = &mut user_where {
            rewrite_expr_columns(
                selection,
                Some(&info.base_column_map),
                &info.view_columns,
                &view_qualifiers,
                &target_qualifier,
            );
        }
        let view_where = info.view_where.clone().map(|mut selection| {
            rewrite_expr_columns(
                &mut selection,
                None,
                &info.view_columns,
                &info.base_qualifiers,
                &target_qualifier,
            );
            selection
        });
        out.selection = combine_where(view_where, user_where);
        out.table = self.relation_object_name(&info.base);
        out.returning = rewrite_returning_items(
            &out.returning,
            info,
            &view_qualifiers,
            &target_qualifier,
        )?;
        Ok(out)
    }

    fn rewrite_auto_delete(
        &self,
        delete: &DeleteStmt,
        info: &ViewDmlInfo,
    ) -> Result<DeleteStmt, DbError> {
        let mut out = delete.clone();
        let view_qualifiers = dml_source_qualifiers(&info.view, delete.alias.as_ref());
        let target_qualifier = target_qualifier(&info.base, delete.alias.as_ref());
        let mut user_where = delete.selection.clone();
        if let Some(selection) = &mut user_where {
            rewrite_expr_columns(
                selection,
                Some(&info.base_column_map),
                &info.view_columns,
                &view_qualifiers,
                &target_qualifier,
            );
        }
        let view_where = info.view_where.clone().map(|mut selection| {
            rewrite_expr_columns(
                &mut selection,
                None,
                &info.view_columns,
                &info.base_qualifiers,
                &target_qualifier,
            );
            selection
        });
        out.selection = combine_where(view_where, user_where);
        out.table = self.relation_object_name(&info.base);
        out.returning = rewrite_returning_items(
            &out.returning,
            info,
            &view_qualifiers,
            &target_qualifier,
        )?;
        Ok(out)
    }

    /// Schema-qualified name of a relation.
    fn relation_object_name(&self, relation: &Relation) -> ObjectName {
        let schema = self
            .catalog
            .namespace_by_oid(relation.namespace)
            .map(|namespace| namespace.name.clone())
            .unwrap_or_else(|_| "public".to_owned());
        ObjectName {
            parts: vec![make_ident(&schema), make_ident(&relation.name)],
            span: Span::default(),
        }
    }
}

/// Builds a `SELECT * [, extra] FROM view [AS alias] [WHERE ...]` used to scan
/// the rows affected by an `INSTEAD OF` trigger.
fn build_view_select(
    view_name: ObjectName,
    alias: Option<Ident>,
    targets: Vec<SelectItem>,
    selection: Option<Expr>,
) -> SelectStmt {
    let alias = alias.map(|name| Alias {
        name,
        columns: Vec::new(),
        span: Span::default(),
    });
    SelectStmt {
        with: None,
        body: SelectBody::Simple(Box::new(SimpleSelect {
            distinct: None,
            targets,
            into: None,
            from: vec![FromItem {
                relation: FromRelation::Table {
                    name: view_name,
                    alias,
                    only: false,
                },
                joins: Vec::new(),
                span: Span::default(),
            }],
            selection,
            group_by: Vec::new(),
            having: None,
            window: Vec::new(),
            span: Span::default(),
        })),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        fetch: None,
        locking: Vec::new(),
        span: Span::default(),
    }
}

/// Rewrites `RETURNING` items of a view DML statement to reference the base
/// table's columns, expanding `*` to the view's column list.
fn rewrite_returning_items(
    items: &[SelectItem],
    info: &ViewDmlInfo,
    view_qualifiers: &[String],
    target_qualifier: &str,
) -> Result<Vec<SelectItem>, DbError> {
    let mut out = Vec::new();
    for item in items {
        match &item.kind {
            SelectItemKind::Wildcard { .. } => {
                for index in 0..info.view_columns.len() {
                    let expression = view_column_source_expr(info, index, target_qualifier)?;
                    out.push(SelectItem {
                        kind: SelectItemKind::Expr(expression),
                        alias: Some(make_ident(&info.view_columns[index])),
                        span: item.span,
                    });
                }
            }
            SelectItemKind::Expr(expr) => {
                if let ExprKind::ColumnRef(reference) = &expr.kind {
                    let name = reference
                        .parts
                        .last()
                        .map(|ident| ident.value.clone())
                        .unwrap_or_default();
                    if let Some(index) = info
                        .view_columns
                        .iter()
                        .position(|candidate| *candidate == name)
                    {
                        let expression = view_column_source_expr(info, index, target_qualifier)?;
                        let alias = item
                            .alias
                            .clone()
                            .unwrap_or_else(|| make_ident(&info.view_columns[index]));
                        out.push(SelectItem {
                            kind: SelectItemKind::Expr(expression),
                            alias: Some(alias),
                            span: item.span,
                        });
                        continue;
                    }
                }
                let mut rewritten = expr.clone();
                rewrite_expr_columns(
                    &mut rewritten,
                    Some(&info.base_column_map),
                    &info.view_columns,
                    view_qualifiers,
                    target_qualifier,
                );
                out.push(SelectItem {
                    kind: SelectItemKind::Expr(rewritten),
                    alias: item.alias.clone(),
                    span: item.span,
                });
            }
        }
    }
    Ok(out)
}

/// Expression that reproduces view column `index` over the base relation.
fn view_column_source_expr(
    info: &ViewDmlInfo,
    index: usize,
    target_qualifier: &str,
) -> Result<Expr, DbError> {
    if let Some(base) = info
        .base_column_map
        .get(index)
        .and_then(|mapping| mapping.clone())
    {
        return Ok(Expr {
            kind: ExprKind::ColumnRef(ColumnRef {
                parts: vec![make_ident(&base)],
            }),
            span: Span::default(),
        });
    }
    if let Some(source) = info.expression_map.get(index).and_then(|e| e.clone()) {
        let mut source = source;
        rewrite_expr_columns(
            &mut source,
            None,
            &info.view_columns,
            &info.base_qualifiers,
            target_qualifier,
        );
        return Ok(source);
    }
    Err(DbError::undefined_column(
        info.view_columns.get(index).map(String::as_str).unwrap_or(""),
    ))
}

/// Rewrites column references of an expression from view columns to base
/// columns and from the source qualifiers to the target qualifier.
fn rewrite_expr_columns(
    expr: &mut Expr,
    mapping: Option<&[Option<String>]>,
    view_columns: &[String],
    source_qualifiers: &[String],
    target_qualifier: &str,
) {
    match &mut expr.kind {
        ExprKind::ColumnRef(reference) => {
            if reference.parts.is_empty() {
                return;
            }
            let len = reference.parts.len();
            if len >= 2
                && source_qualifiers
                    .iter()
                    .any(|qualifier| *qualifier == reference.parts[len - 2].value)
            {
                reference.parts[len - 2].value = target_qualifier.to_owned();
                reference.parts[len - 2].quoted = false;
            }
            if let Some(mapping) = mapping {
                let last = reference
                    .parts
                    .last()
                    .map(|ident| ident.value.clone())
                    .unwrap_or_default();
                if let Some(index) = view_columns.iter().position(|column| *column == last)
                    && let Some(Some(base)) = mapping.get(index)
                {
                    let last = reference.parts.last_mut().expect("checked non-empty");
                    last.value = base.clone();
                    last.quoted = false;
                }
            }
        }
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::IsNull { expr: inner, .. }
        | ExprKind::IsBool { expr: inner, .. }
        | ExprKind::IsJson { expr: inner, .. }
        | ExprKind::Cast { expr: inner, .. }
        | ExprKind::Collate { expr: inner, .. }
        | ExprKind::Nested(inner)
        | ExprKind::FieldAccess { expr: inner, .. } => {
            rewrite_expr_columns(
                inner,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
        }
        ExprKind::Subscript {
            expr: inner,
            lower,
            upper,
            ..
        } => {
            rewrite_expr_columns(
                inner,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
            if let Some(lower) = lower {
                rewrite_expr_columns(
                    lower,
                    mapping,
                    view_columns,
                    source_qualifiers,
                    target_qualifier,
                );
            }
            if let Some(upper) = upper {
                rewrite_expr_columns(
                    upper,
                    mapping,
                    view_columns,
                    source_qualifiers,
                    target_qualifier,
                );
            }
        }
        ExprKind::Binary { left, right, .. }
        | ExprKind::IsDistinctFrom { left, right, .. }
        | ExprKind::NullIf { left, right } => {
            rewrite_expr_columns(
                left,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
            rewrite_expr_columns(
                right,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
        }
        ExprKind::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            rewrite_expr_columns(
                inner,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
            rewrite_expr_columns(
                low,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
            rewrite_expr_columns(
                high,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
        }
        ExprKind::InList {
            expr: inner, list, ..
        } => {
            rewrite_expr_columns(
                inner,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
            for item in list {
                rewrite_expr_columns(
                    item,
                    mapping,
                    view_columns,
                    source_qualifiers,
                    target_qualifier,
                );
            }
        }
        ExprKind::InSubquery { expr: inner, .. } => {
            rewrite_expr_columns(
                inner,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
        }
        ExprKind::Like {
            expr: inner,
            pattern,
            escape,
            ..
        } => {
            rewrite_expr_columns(
                inner,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
            rewrite_expr_columns(
                pattern,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
            if let Some(escape) = escape {
                rewrite_expr_columns(
                    escape,
                    mapping,
                    view_columns,
                    source_qualifiers,
                    target_qualifier,
                );
            }
        }
        ExprKind::Case(case) => {
            if let Some(operand) = &mut case.operand {
                rewrite_expr_columns(
                    operand,
                    mapping,
                    view_columns,
                    source_qualifiers,
                    target_qualifier,
                );
            }
            for when in &mut case.whens {
                rewrite_expr_columns(
                    &mut when.condition,
                    mapping,
                    view_columns,
                    source_qualifiers,
                    target_qualifier,
                );
                rewrite_expr_columns(
                    &mut when.result,
                    mapping,
                    view_columns,
                    source_qualifiers,
                    target_qualifier,
                );
            }
            if let Some(otherwise) = &mut case.else_result {
                rewrite_expr_columns(
                    otherwise,
                    mapping,
                    view_columns,
                    source_qualifiers,
                    target_qualifier,
                );
            }
        }
        ExprKind::Function(call) => {
            for arg in &mut call.args {
                let FunctionArg::Expr(argument) = arg;
                rewrite_expr_columns(
                    argument,
                    mapping,
                    view_columns,
                    source_qualifiers,
                    target_qualifier,
                );
            }
            if let Some(filter) = &mut call.filter {
                rewrite_expr_columns(
                    filter,
                    mapping,
                    view_columns,
                    source_qualifiers,
                    target_qualifier,
                );
            }
        }
        ExprKind::Coalesce(items)
        | ExprKind::Greatest(items)
        | ExprKind::Least(items)
        | ExprKind::Grouping(items)
        | ExprKind::Array(items)
        | ExprKind::Row(items) => {
            for item in items {
                rewrite_expr_columns(
                    item,
                    mapping,
                    view_columns,
                    source_qualifiers,
                    target_qualifier,
                );
            }
        }
        ExprKind::AnyAll(anyall) => {
            rewrite_expr_columns(
                &mut anyall.left,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
            if let AnyAllRight::Array(expression) = &mut anyall.right {
                rewrite_expr_columns(
                    expression,
                    mapping,
                    view_columns,
                    source_qualifiers,
                    target_qualifier,
                );
            }
        }
        ExprKind::JsonFunction(function) => {
            rewrite_expr_columns(
                &mut function.context,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
            rewrite_expr_columns(
                &mut function.path,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
        }
        ExprKind::JsonTable(table) => {
            rewrite_expr_columns(
                &mut table.context,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
            rewrite_expr_columns(
                &mut table.path,
                mapping,
                view_columns,
                source_qualifiers,
                target_qualifier,
            );
            for column in &mut table.columns {
                if let Some(path) = &mut column.path {
                    rewrite_expr_columns(
                        path,
                        mapping,
                        view_columns,
                        source_qualifiers,
                        target_qualifier,
                    );
                }
            }
        }
        _ => {}
    }
}

/// Combines the view's `WHERE` predicate with the user's `WHERE` predicate.
fn combine_where(view_where: Option<Expr>, user_where: Option<Expr>) -> Option<Expr> {
    match (view_where, user_where) {
        (Some(left), Some(right)) => {
            let span = left.span;
            Some(Expr {
                kind: ExprKind::Binary {
                    op: BinaryOp::And,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                span,
            })
        }
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (None, None) => None,
    }
}

/// Qualifiers that may refer to the view in a DML statement.
fn dml_source_qualifiers(view: &Relation, alias: Option<&Ident>) -> Vec<String> {
    match alias {
        Some(alias) => vec![alias.value.clone(), view.name.clone()],
        None => vec![view.name.clone()],
    }
}

/// Qualifier that will refer to the base relation after the rewrite.
fn target_qualifier(base: &Relation, alias: Option<&Ident>) -> String {
    match alias {
        Some(alias) => alias.value.clone(),
        None => base.name.clone(),
    }
}

/// Builds an identifier from `name`.
fn make_ident(name: &str) -> Ident {
    Ident {
        value: name.to_owned(),
        quoted: false,
        span: Span::default(),
    }
}

/// Error for inserting into a non-updatable view column.
fn cannot_insert_column_error(view: &str, column: &str) -> DbError {
    DbError::new(
        "55000",
        format!("cannot insert into column \"{column}\" of view \"{view}\""),
    )
    .with_detail("View columns that are not columns of their base relation are not updatable.")
}

/// Error for updating a non-updatable view column.
fn cannot_update_column_error(view: &str, column: &str) -> DbError {
    DbError::new(
        "55000",
        format!("cannot update column \"{column}\" of view \"{view}\""),
    )
    .with_detail("View columns that are not columns of their base relation are not updatable.")
}

/// PostgreSQL-style error for DML on a view that cannot be updated.
fn non_updatable_view_error(view: &str, event: &str) -> DbError {
    let (message, hint) = match event {
        "INSERT" => (
            format!("cannot insert into view \"{view}\""),
            "To enable inserting into the view, provide an INSTEAD OF INSERT trigger or an unconditional ON INSERT DO INSTEAD rule.",
        ),
        "UPDATE" => (
            format!("cannot update view \"{view}\""),
            "To enable updating the view, provide an INSTEAD OF UPDATE trigger or an unconditional ON UPDATE DO INSTEAD rule.",
        ),
        "DELETE" => (
            format!("cannot delete from view \"{view}\""),
            "To enable deleting from the view, provide an INSTEAD OF DELETE trigger or an unconditional ON DELETE DO INSTEAD rule.",
        ),
        _ => (format!("cannot modify view \"{view}\""), ""),
    };
    let error = DbError::new("55000", message).with_detail(
        "Views that do not select from a single table or view are not automatically updatable.",
    );
    if hint.is_empty() {
        error
    } else {
        error.with_hint(hint)
    }
}

/// Projects rows through a `RETURNING` target list for an `INSTEAD OF` trigger.
fn project_view_returning(
    items: &[SelectItem],
    names: &[String],
    types: &[u32],
    rows: &[Vec<Datum>],
    user: &str,
) -> Result<(Vec<rusty_pgwire::FieldDescription>, Vec<Vec<Datum>>), DbError> {
    enum ProjectItem {
        Column {
            index: usize,
            name: String,
            type_oid: u32,
        },
        Expression {
            expr: Expr,
            name: String,
        },
    }
    let mut project = Vec::new();
    for item in items {
        match &item.kind {
            SelectItemKind::Wildcard { .. } => {
                for (index, name) in names.iter().enumerate() {
                    project.push(ProjectItem::Column {
                        index,
                        name: name.clone(),
                        type_oid: types.get(index).copied().unwrap_or(oid::OID_TEXT),
                    });
                }
            }
            SelectItemKind::Expr(expr) => {
                if let ExprKind::ColumnRef(reference) = &expr.kind {
                    let name = reference
                        .parts
                        .last()
                        .map(|ident| ident.value.clone())
                        .unwrap_or_default();
                    if let Some(index) = names.iter().position(|candidate| *candidate == name) {
                        let output_name = item
                            .alias
                            .as_ref()
                            .map(|alias| alias.value.clone())
                            .unwrap_or_else(|| names[index].clone());
                        project.push(ProjectItem::Column {
                            index,
                            name: output_name,
                            type_oid: types.get(index).copied().unwrap_or(oid::OID_TEXT),
                        });
                        continue;
                    }
                }
                let output_name = item
                    .alias
                    .as_ref()
                    .map(|alias| alias.value.clone())
                    .unwrap_or_else(|| "?column?".to_owned());
                project.push(ProjectItem::Expression {
                    expr: expr.clone(),
                    name: output_name,
                });
            }
        }
    }
    let mut fields = Vec::with_capacity(project.len());
    for item in &project {
        match item {
            ProjectItem::Column { name, type_oid, .. } => {
                fields.push(field_description(name.clone(), *type_oid));
            }
            ProjectItem::Expression { .. } => {
                fields.push(field_description("?column?", oid::OID_TEXT));
            }
        }
    }
    let mut out_rows = Vec::with_capacity(rows.len());
    for (row_index, row) in rows.iter().enumerate() {
        let mut out_row = Vec::with_capacity(project.len());
        for (item_index, item) in project.iter().enumerate() {
            match item {
                ProjectItem::Column { index, .. } => {
                    out_row.push(row.get(*index).cloned().unwrap_or(Datum::Null));
                }
                ProjectItem::Expression { expr, name } => {
                    let text = rusty_sql::deparse_expr(expr);
                    let value = super::eval_row_expr_as(&text, names, row, user)?;
                    if row_index == 0 {
                        let type_oid = match &value {
                            Datum::Null => oid::OID_TEXT,
                            other => {
                                let type_oid = other.type_oid();
                                if type_oid == oid::OID_INVALID {
                                    oid::OID_TEXT
                                } else {
                                    type_oid
                                }
                            }
                        };
                        if let Some(field) = fields.get_mut(item_index) {
                            *field = field_description(name.clone(), type_oid);
                        }
                    }
                    out_row.push(value);
                }
            }
        }
        out_rows.push(out_row);
    }
    Ok((fields, out_rows))
}

/// Returns whether `expr` contains an aggregate or window function call.
fn expr_contains_aggregate_or_window(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Function(call) => {
            if call.over.is_some() {
                return true;
            }
            let name = call
                .name
                .parts
                .last()
                .map(|ident| ident.value.to_ascii_lowercase())
                .unwrap_or_default();
            if is_aggregate_name(&name) {
                return true;
            }
            call.args.iter().any(|arg| {
                let FunctionArg::Expr(argument) = arg;
                expr_contains_aggregate_or_window(argument)
            }) || call.filter.as_deref().is_some_and(expr_contains_aggregate_or_window)
        }
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::IsNull { expr: inner, .. }
        | ExprKind::IsBool { expr: inner, .. }
        | ExprKind::IsJson { expr: inner, .. }
        | ExprKind::Cast { expr: inner, .. }
        | ExprKind::Collate { expr: inner, .. }
        | ExprKind::Nested(inner)
        | ExprKind::FieldAccess { expr: inner, .. } => {
            expr_contains_aggregate_or_window(inner)
        }
        ExprKind::Subscript {
            expr: inner,
            lower,
            upper,
            ..
        } => {
            expr_contains_aggregate_or_window(inner)
                || lower
                    .as_deref()
                    .is_some_and(expr_contains_aggregate_or_window)
                || upper
                    .as_deref()
                    .is_some_and(expr_contains_aggregate_or_window)
        }
        ExprKind::Binary { left, right, .. }
        | ExprKind::IsDistinctFrom { left, right, .. }
        | ExprKind::NullIf { left, right } => {
            expr_contains_aggregate_or_window(left) || expr_contains_aggregate_or_window(right)
        }
        ExprKind::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            expr_contains_aggregate_or_window(inner)
                || expr_contains_aggregate_or_window(low)
                || expr_contains_aggregate_or_window(high)
        }
        ExprKind::InList {
            expr: inner, list, ..
        } => {
            expr_contains_aggregate_or_window(inner)
                || list.iter().any(expr_contains_aggregate_or_window)
        }
        ExprKind::InSubquery { expr: inner, .. } => expr_contains_aggregate_or_window(inner),
        ExprKind::Like {
            expr: inner,
            pattern,
            escape,
            ..
        } => {
            expr_contains_aggregate_or_window(inner)
                || expr_contains_aggregate_or_window(pattern)
                || escape
                    .as_deref()
                    .is_some_and(expr_contains_aggregate_or_window)
        }
        ExprKind::Case(case) => {
            case.operand
                .as_deref()
                .is_some_and(expr_contains_aggregate_or_window)
                || case.whens.iter().any(|when| {
                    expr_contains_aggregate_or_window(&when.condition)
                        || expr_contains_aggregate_or_window(&when.result)
                })
                || case
                    .else_result
                    .as_deref()
                    .is_some_and(expr_contains_aggregate_or_window)
        }
        ExprKind::Coalesce(items)
        | ExprKind::Greatest(items)
        | ExprKind::Least(items)
        | ExprKind::Grouping(items)
        | ExprKind::Array(items)
        | ExprKind::Row(items) => items.iter().any(expr_contains_aggregate_or_window),
        ExprKind::AnyAll(anyall) => {
            expr_contains_aggregate_or_window(&anyall.left)
                || match &anyall.right {
                    AnyAllRight::Array(expression) => {
                        expr_contains_aggregate_or_window(expression)
                    }
                    AnyAllRight::Subquery(_) => false,
                }
        }
        ExprKind::JsonFunction(function) => {
            expr_contains_aggregate_or_window(&function.context)
                || expr_contains_aggregate_or_window(&function.path)
        }
        ExprKind::JsonTable(table) => {
            expr_contains_aggregate_or_window(&table.context)
                || expr_contains_aggregate_or_window(&table.path)
        }
        _ => false,
    }
}

/// Returns whether `name` is a built-in aggregate function name.
fn is_aggregate_name(name: &str) -> bool {
    matches!(
        name,
        "count"
            | "sum"
            | "avg"
            | "min"
            | "max"
            | "array_agg"
            | "string_agg"
            | "bool_and"
            | "bool_or"
            | "every"
            | "bit_and"
            | "bit_or"
            | "bit_xor"
            | "json_agg"
            | "jsonb_agg"
            | "json_object_agg"
            | "jsonb_object_agg"
            | "stddev"
            | "stddev_pop"
            | "stddev_samp"
            | "variance"
            | "var_pop"
            | "var_samp"
            | "percentile_cont"
            | "percentile_disc"
            | "mode"
            | "rank"
            | "dense_rank"
            | "row_number"
            | "lag"
            | "lead"
            | "first_value"
            | "last_value"
            | "nth_value"
            | "ntile"
            | "cume_dist"
            | "percent_rank"
    )
}
