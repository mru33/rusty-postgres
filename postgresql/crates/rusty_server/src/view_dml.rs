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
    Alias, AnyAllRight, BinaryOp, ColumnRef, ConflictAction, ConflictTarget, ConflictTargetItem,
    DeleteStmt, FromItem, FromRelation, Ident, InsertStmt, Literal, MergeAction,
    MergeStmt, OnConflict, SelectItem, SelectItemKind, SimpleSelect, UpdateStmt,
};
use rusty_sql::Span;

/// Result of handling a DML statement aimed at a view.
pub(super) enum ViewDmlOutcome {
    /// The statement was rewritten to target the base relation, together with
    /// the `WITH CHECK OPTION` predicates to enforce on new rows.
    Rewritten(Statement, Vec<ViewCheck>),
    /// The statement was handled by `INSTEAD OF` triggers.
    Executed(QueryResult),
}

/// A view `WITH CHECK OPTION` predicate to validate against modified rows.
#[derive(Clone, Debug)]
pub(super) struct ViewCheck {
    /// OID of the base relation the predicate applies to.
    pub relation_oid: u32,
    /// Name of the view that defines the check option.
    pub view_name: String,
    /// SQL predicate over the base relation's columns.
    pub expression: String,
}

/// One level of an auto-updatable view chain.
struct ViewDmlLevel {
    /// The view relation at this level.
    view: Relation,
    /// The immediate base relation, which may itself be a view.
    base_relation: Relation,
    /// Visible column names of the view, in output order.
    view_columns: Vec<String>,
    /// For each view column, the immediate base column it selects, if it is a
    /// plain column reference.
    base_column_map: Vec<Option<String>>,
    /// For each view column, the target expression when it is not a plain
    /// column reference, in terms of the immediate base relation.
    expression_map: Vec<Option<Expr>>,
    /// The view's own `WHERE` predicate, in terms of the immediate base
    /// relation.
    view_where: Option<Expr>,
    /// Names used to qualify the immediate base relation inside the view
    /// definition.
    base_qualifiers: Vec<String>,
    /// `WITH CHECK OPTION` of the view (`LOCAL`/`CASCADED`).
    check_option: Option<String>,
}

/// Mapping of one view column to the final base table.
#[derive(Clone)]
struct ResolvedColumn {
    /// The final base column, when the view column is a plain column reference
    /// all the way down the chain.
    base_column: Option<String>,
    /// The expression over the final base table otherwise.
    expression: Option<Expr>,
}

/// Column mapping of one automatically updatable view chain.
struct ViewDmlInfo {
    /// The top view relation.
    view: Relation,
    /// The final base table of the chain.
    base: Relation,
    /// Visible column names of the top view, in output order.
    view_columns: Vec<String>,
    /// For each top view column, the base column it selects, if it is a plain
    /// column reference all the way down the chain.
    base_column_map: Vec<Option<String>>,
    /// For each top view column, the target expression when it is not a plain
    /// column reference.
    expression_map: Vec<Option<Expr>>,
    /// Combined `WHERE` predicates of every view in the chain, in terms of the
    /// final base relation.
    view_where: Option<Expr>,
    /// Names used to qualify the final base relation inside the combined
    /// predicate.
    base_qualifiers: Vec<String>,
    /// Check option predicates to enforce on inserted/updated rows.
    check_predicates: Vec<ViewCheck>,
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
            Statement::Merge(merge) => (&merge.target, "MERGE"),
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
        if event == "MERGE" {
            let replication_role = session_replication_role();
            let has_instead_of = self.ddl.triggers.values().any(|trigger| {
                trigger.relation == relation.oid.value()
                    && trigger_fires_in_role(trigger.fire_mode, &replication_role)
                    && trigger.for_each_row
                    && trigger.timing.eq_ignore_ascii_case("INSTEAD OF")
            });
            if has_instead_of {
                return Err(DbError::new(
                    "0A000",
                    format!(
                        "MERGE is not supported on view \"{}\" with INSTEAD OF triggers",
                        relation.name
                    ),
                ));
            }
        } else {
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
        }
        let Some(info) = self.analyze_view_dml(&relation, &meta)? else {
            return Err(non_updatable_view_error(&relation.name, event));
        };
        let rewritten = self.rewrite_auto_view_dml(statement, &info)?;
        let checks = if matches!(
            statement,
            Statement::Insert(_) | Statement::Update(_) | Statement::Merge(_)
        ) {
            info.check_predicates.clone()
        } else {
            Vec::new()
        };
        Ok(Some(ViewDmlOutcome::Rewritten(rewritten, checks)))
    }

    /// Parses one view definition into a chain level.
    fn parse_view_dml_level(
        &self,
        view: &Relation,
        meta: &ViewMeta,
    ) -> Result<Option<ViewDmlLevel>, DbError> {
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
        if !matches!(
            base.relkind,
            RelKind::Table | RelKind::PartitionedTable | RelKind::View
        ) {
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
        Ok(Some(ViewDmlLevel {
            view: view.clone(),
            base_relation: base,
            view_columns,
            base_column_map,
            expression_map,
            view_where: simple.selection.clone(),
            base_qualifiers,
            check_option: meta.check_option.clone(),
        }))
    }

    /// Parses a view chain and derives its final base table and column
    /// mapping, or returns `None` when some view is not automatically
    /// updatable.
    fn analyze_view_dml(
        &self,
        view: &Relation,
        meta: &ViewMeta,
    ) -> Result<Option<ViewDmlInfo>, DbError> {
        let mut levels = Vec::new();
        let mut current_view = view.clone();
        let mut current_meta = meta.clone();
        let mut seen = std::collections::BTreeSet::new();
        loop {
            if levels.len() >= 100 {
                return Err(DbError::new(
                    "55000",
                    "view nesting depth limit exceeded",
                ));
            }
            if !seen.insert(current_view.oid.value()) {
                return Err(DbError::new(
                    "42P17",
                    "infinite recursion detected in view definition",
                ));
            }
            let Some(level) = self.parse_view_dml_level(&current_view, &current_meta)? else {
                return Ok(None);
            };
            let base_relation = level.base_relation.clone();
            levels.push(level);
            if matches!(
                base_relation.relkind,
                RelKind::Table | RelKind::PartitionedTable
            ) {
                break;
            }
            if base_relation.relkind != RelKind::View {
                return Ok(None);
            }
            let Some(base_meta) = self.ddl.views.get(&base_relation.oid.value()).cloned() else {
                return Ok(None);
            };
            if base_meta.materialized {
                return Ok(None);
            }
            current_view = base_relation;
            current_meta = base_meta;
        }
        let base = levels
            .last()
            .expect("a view chain has at least one level")
            .base_relation
            .clone();
        let final_columns: Vec<String> = base
            .visible_attributes()
            .map(|attribute| attribute.name.clone())
            .collect();
        let final_resolved: Vec<ResolvedColumn> = final_columns
            .iter()
            .map(|column| ResolvedColumn {
                base_column: Some(column.clone()),
                expression: None,
            })
            .collect();
        let mut resolved: Vec<Vec<ResolvedColumn>> = vec![Vec::new(); levels.len()];
        let mut where_finals: Vec<Option<Expr>> = vec![None; levels.len()];
        for index in (0..levels.len()).rev() {
            let level = &levels[index];
            let (source_columns, source_resolved_owned) = if index + 1 == levels.len() {
                (final_columns.clone(), final_resolved.clone())
            } else {
                (
                    levels[index + 1].view_columns.clone(),
                    resolved[index + 1].clone(),
                )
            };
            let source_columns = source_columns.as_slice();
            let source_resolved = source_resolved_owned.as_slice();
            let mut columns = Vec::with_capacity(level.view_columns.len());
            for column_index in 0..level.view_columns.len() {
                if let Some(base_column) = level
                    .base_column_map
                    .get(column_index)
                    .and_then(|mapping| mapping.clone())
                {
                    if let Some(position) = source_columns
                        .iter()
                        .position(|candidate| *candidate == base_column)
                    {
                        columns.push(source_resolved[position].clone());
                    } else {
                        columns.push(ResolvedColumn {
                            base_column: None,
                            expression: None,
                        });
                    }
                } else if let Some(expression) = level
                    .expression_map
                    .get(column_index)
                    .and_then(|expression| expression.clone())
                {
                    let mut mapped = expression;
                    rewrite_expr_to_base(
                        &mut mapped,
                        source_columns,
                        source_resolved,
                        &level.base_qualifiers,
                        &base.name,
                    );
                    columns.push(ResolvedColumn {
                        base_column: None,
                        expression: Some(mapped),
                    });
                } else {
                    columns.push(ResolvedColumn {
                        base_column: None,
                        expression: None,
                    });
                }
            }
            resolved[index] = columns;
            if let Some(selection) = &level.view_where {
                let mut mapped = selection.clone();
                rewrite_expr_to_base(
                    &mut mapped,
                    source_columns,
                    source_resolved,
                    &level.base_qualifiers,
                    &base.name,
                );
                where_finals[index] = Some(mapped);
            }
        }
        let top = &levels[0];
        let top_resolved = &resolved[0];
        let base_column_map: Vec<Option<String>> = top_resolved
            .iter()
            .map(|column| column.base_column.clone())
            .collect();
        let expression_map: Vec<Option<Expr>> = top_resolved
            .iter()
            .map(|column| column.expression.clone())
            .collect();
        let mut view_where: Option<Expr> = None;
        for selection in &where_finals {
            view_where = combine_where(view_where, selection.clone());
        }
        let mut check_predicates = Vec::new();
        let mut cascade = false;
        for (index, level) in levels.iter().enumerate() {
            if (cascade || level.check_option.is_some())
                && let Some(selection) = &where_finals[index]
            {
                check_predicates.push(ViewCheck {
                    relation_oid: base.oid.value(),
                    view_name: level.view.name.clone(),
                    expression: rusty_sql::deparse_expr(selection),
                });
            }
            if level.check_option.as_deref() == Some("CASCADED") {
                cascade = true;
            }
        }
        Ok(Some(ViewDmlInfo {
            view: top.view.clone(),
            base: base.clone(),
            view_columns: top.view_columns.clone(),
            base_column_map,
            expression_map,
            view_where,
            base_qualifiers: vec![base.name.clone()],
            check_predicates,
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
            "rustycolumnar",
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
            Statement::Merge(merge) => {
                Ok(Statement::Merge(self.rewrite_auto_merge(merge, info)?))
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
        if let Some(on_conflict) = &insert.on_conflict {
            out.on_conflict = Some(rewrite_on_conflict(
                on_conflict,
                info,
                &view_qualifiers,
                &target_qualifier,
            )?);
        }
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

    fn rewrite_auto_merge(
        &self,
        merge: &MergeStmt,
        info: &ViewDmlInfo,
    ) -> Result<MergeStmt, DbError> {
        let mut out = merge.clone();
        let view_qualifiers = dml_source_qualifiers(&info.view, merge.target_alias.as_ref());
        let target_qualifier = target_qualifier(&info.base, merge.target_alias.as_ref());
        rewrite_target_expr_columns(
            &mut out.on,
            &info.base_column_map,
            &info.view_columns,
            &view_qualifiers,
            &target_qualifier,
            false,
        );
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
        if let Some(selection) = combine_where(view_where, Some(out.on.clone())) {
            out.on = selection;
        }
        for when in &mut out.whens {
            if let Some(condition) = &mut when.condition {
                rewrite_target_expr_columns(
                    condition,
                    &info.base_column_map,
                    &info.view_columns,
                    &view_qualifiers,
                    &target_qualifier,
                    false,
                );
            }
            match &mut when.action {
                MergeAction::Update { assignments } => {
                    for assignment in assignments {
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
                        rewrite_target_expr_columns(
                            &mut assignment.value,
                            &info.base_column_map,
                            &info.view_columns,
                            &view_qualifiers,
                            &target_qualifier,
                            false,
                        );
                    }
                }
                MergeAction::Insert {
                    columns, values, ..
                } => {
                    if columns.is_empty() {
                        let mut mapped = Vec::with_capacity(info.view_columns.len());
                        for (index, view_column) in info.view_columns.iter().enumerate() {
                            let Some(base) = info.base_column_map[index].as_ref() else {
                                return Err(cannot_insert_column_error(
                                    &info.view.name,
                                    view_column,
                                ));
                            };
                            mapped.push(make_ident(base));
                        }
                        *columns = mapped;
                    } else {
                        for column in columns.iter_mut() {
                            let Some(index) = info
                                .view_columns
                                .iter()
                                .position(|candidate| *candidate == column.value)
                            else {
                                return Err(DbError::undefined_column(&column.value));
                            };
                            let Some(base) = info.base_column_map[index].as_ref() else {
                                return Err(cannot_insert_column_error(
                                    &info.view.name,
                                    &column.value,
                                ));
                            };
                            column.value = base.clone();
                            column.quoted = false;
                        }
                    }
                    for value in values.iter_mut() {
                        rewrite_target_expr_columns(
                            value,
                            &info.base_column_map,
                            &info.view_columns,
                            &view_qualifiers,
                            &target_qualifier,
                            false,
                        );
                    }
                }
                MergeAction::Delete | MergeAction::DoNothing => {}
            }
        }
        out.target = self.relation_object_name(&info.base);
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
        column_types: Vec::new(),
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

/// Rewrites an `ON CONFLICT` clause of an `INSERT` through a view so that
/// its conflict target and `DO UPDATE` expressions refer to base columns.
fn rewrite_on_conflict(
    conflict: &OnConflict,
    info: &ViewDmlInfo,
    view_qualifiers: &[String],
    target_qualifier: &str,
) -> Result<OnConflict, DbError> {
    let mut out = conflict.clone();
    if let Some(target) = &conflict.target {
        out.target = Some(match target {
            ConflictTarget::Columns(columns) => {
                let mut mapped = Vec::with_capacity(columns.len());
                for column in columns {
                    let Some(index) = info
                        .view_columns
                        .iter()
                        .position(|candidate| *candidate == column.value)
                    else {
                        return Err(DbError::undefined_column(&column.value));
                    };
                    let Some(base) = info.base_column_map[index].as_ref() else {
                        return Err(cannot_conflict_column_error(&info.view.name, &column.value));
                    };
                    mapped.push(make_ident(base));
                }
                ConflictTarget::Columns(mapped)
            }
            ConflictTarget::Expressions(items) => {
                let mut mapped = Vec::with_capacity(items.len());
                for item in items {
                    if let ExprKind::ColumnRef(reference) = &item.expr.kind {
                        let name = reference
                            .parts
                            .last()
                            .map(|ident| ident.value.clone())
                            .unwrap_or_default();
                        if let Some(index) = info
                            .view_columns
                            .iter()
                            .position(|candidate| *candidate == name)
                            && info.base_column_map[index].is_none()
                        {
                            return Err(cannot_conflict_column_error(&info.view.name, &name));
                        }
                    }
                    let mut expr = item.expr.clone();
                    rewrite_target_expr_columns(
                        &mut expr,
                        &info.base_column_map,
                        &info.view_columns,
                        view_qualifiers,
                        target_qualifier,
                        false,
                    );
                    mapped.push(ConflictTargetItem {
                        expr,
                        opclass: item.opclass.clone(),
                    });
                }
                ConflictTarget::Expressions(mapped)
            }
            ConflictTarget::Constraint(name) => ConflictTarget::Constraint(name.clone()),
        });
    }
    if let Some(target_where) = &mut out.target_where {
        rewrite_target_expr_columns(
            target_where,
            &info.base_column_map,
            &info.view_columns,
            view_qualifiers,
            target_qualifier,
            false,
        );
    }
    match &mut out.action {
        ConflictAction::DoNothing => {}
        ConflictAction::DoUpdate {
            assignments,
            where_clause,
        } => {
            for assignment in assignments.iter_mut() {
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
                rewrite_target_expr_columns(
                    &mut assignment.value,
                    &info.base_column_map,
                    &info.view_columns,
                    view_qualifiers,
                    target_qualifier,
                    true,
                );
            }
            if let Some(where_clause) = where_clause {
                rewrite_target_expr_columns(
                    where_clause,
                    &info.base_column_map,
                    &info.view_columns,
                    view_qualifiers,
                    target_qualifier,
                    true,
                );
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
                parts: vec![make_ident(target_qualifier), make_ident(&base)],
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
    transform_column_refs(expr, &mut |expr| {
        let ExprKind::ColumnRef(reference) = &mut expr.kind else {
            return;
        };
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
    });
}

/// Rewrites an expression over `source_columns` into final base table terms.
fn rewrite_expr_to_base(
    expr: &mut Expr,
    source_columns: &[String],
    source_resolved: &[ResolvedColumn],
    source_qualifiers: &[String],
    base_qualifier: &str,
) {
    transform_column_refs(expr, &mut |expr| {
        let ExprKind::ColumnRef(reference) = &expr.kind else {
            return;
        };
        if reference.parts.is_empty() {
            return;
        }
        let len = reference.parts.len();
        if len >= 2
            && !source_qualifiers
                .iter()
                .any(|qualifier| *qualifier == reference.parts[len - 2].value)
        {
            return;
        }
        let name = reference
            .parts
            .last()
            .map(|ident| ident.value.clone())
            .unwrap_or_default();
        let Some(position) = source_columns
            .iter()
            .position(|candidate| *candidate == name)
        else {
            return;
        };
        let resolved = &source_resolved[position];
        if let Some(base_column) = &resolved.base_column {
            *expr = Expr {
                kind: ExprKind::ColumnRef(ColumnRef {
                    parts: vec![make_ident(base_qualifier), make_ident(base_column)],
                }),
                span: expr.span,
            };
        } else if let Some(expression) = &resolved.expression {
            *expr = expression.clone();
        }
    });
}

/// Rewrites target-view column references in expressions while leaving
/// references qualified with other relations (such as a MERGE source) intact.
fn rewrite_target_expr_columns(
    expr: &mut Expr,
    mapping: &[Option<String>],
    view_columns: &[String],
    view_qualifiers: &[String],
    target_qualifier: &str,
    map_excluded: bool,
) {
    transform_column_refs(expr, &mut |expr| {
        let ExprKind::ColumnRef(reference) = &mut expr.kind else {
            return;
        };
        if reference.parts.is_empty() {
            return;
        }
        let len = reference.parts.len();
        let map_column = if len == 1 {
            true
        } else {
            let qualifier = reference.parts[len - 2].value.clone();
            if view_qualifiers
                .iter()
                .any(|candidate| *candidate == qualifier)
            {
                reference.parts[len - 2].value = target_qualifier.to_owned();
                reference.parts[len - 2].quoted = false;
                true
            } else {
                map_excluded && qualifier.eq_ignore_ascii_case("excluded")
            }
        };
        if !map_column {
            return;
        }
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
    });
}

/// Applies `f` to every column reference in `expr`.
fn transform_column_refs(expr: &mut Expr, f: &mut impl FnMut(&mut Expr)) {
    match &mut expr.kind {
        ExprKind::ColumnRef(_) => f(expr),
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::IsNull { expr: inner, .. }
        | ExprKind::IsBool { expr: inner, .. }
        | ExprKind::IsJson { expr: inner, .. }
        | ExprKind::Cast { expr: inner, .. }
        | ExprKind::Collate { expr: inner, .. }
        | ExprKind::Nested(inner)
        | ExprKind::FieldAccess { expr: inner, .. } => transform_column_refs(inner, f),
        ExprKind::Subscript {
            expr: inner,
            lower,
            upper,
            ..
        } => {
            transform_column_refs(inner, f);
            if let Some(lower) = lower {
                transform_column_refs(lower, f);
            }
            if let Some(upper) = upper {
                transform_column_refs(upper, f);
            }
        }
        ExprKind::Binary { left, right, .. }
        | ExprKind::IsDistinctFrom { left, right, .. }
        | ExprKind::NullIf { left, right } => {
            transform_column_refs(left, f);
            transform_column_refs(right, f);
        }
        ExprKind::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            transform_column_refs(inner, f);
            transform_column_refs(low, f);
            transform_column_refs(high, f);
        }
        ExprKind::InList {
            expr: inner, list, ..
        } => {
            transform_column_refs(inner, f);
            for item in list {
                transform_column_refs(item, f);
            }
        }
        ExprKind::InSubquery { expr: inner, .. } => transform_column_refs(inner, f),
        ExprKind::Like {
            expr: inner,
            pattern,
            escape,
            ..
        } => {
            transform_column_refs(inner, f);
            transform_column_refs(pattern, f);
            if let Some(escape) = escape {
                transform_column_refs(escape, f);
            }
        }
        ExprKind::Case(case) => {
            if let Some(operand) = &mut case.operand {
                transform_column_refs(operand, f);
            }
            for when in &mut case.whens {
                transform_column_refs(&mut when.condition, f);
                transform_column_refs(&mut when.result, f);
            }
            if let Some(otherwise) = &mut case.else_result {
                transform_column_refs(otherwise, f);
            }
        }
        ExprKind::Function(call) => {
            for arg in &mut call.args {
                transform_column_refs(arg.expr_mut(), f);
            }
            if let Some(filter) = &mut call.filter {
                transform_column_refs(filter, f);
            }
        }
        ExprKind::Coalesce(items)
        | ExprKind::Greatest(items)
        | ExprKind::Least(items)
        | ExprKind::Grouping(items)
        | ExprKind::Array(items)
        | ExprKind::Row(items) => {
            for item in items {
                transform_column_refs(item, f);
            }
        }
        ExprKind::AnyAll(anyall) => {
            transform_column_refs(&mut anyall.left, f);
            if let AnyAllRight::Array(expression) = &mut anyall.right {
                transform_column_refs(expression, f);
            }
        }
        ExprKind::JsonFunction(function) => {
            transform_column_refs(&mut function.context, f);
            transform_column_refs(&mut function.path, f);
        }
        ExprKind::JsonTable(table) => {
            transform_column_refs(&mut table.context, f);
            transform_column_refs(&mut table.path, f);
            for column in &mut table.columns {
                if let Some(path) = &mut column.path {
                    transform_column_refs(path, f);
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

/// Error for using a non-updatable view column as an `ON CONFLICT` target.
fn cannot_conflict_column_error(view: &str, column: &str) -> DbError {
    DbError::new(
        "55000",
        format!("cannot use column \"{column}\" of view \"{view}\" in ON CONFLICT"),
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
        "MERGE" => (
            format!("cannot merge into view \"{view}\""),
            "To enable merging into the view, provide an INSTEAD OF trigger or an unconditional ON MERGE DO INSTEAD rule.",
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
            call.args
                .iter()
                .any(|arg| expr_contains_aggregate_or_window(arg.expr()))
                || call.filter.as_deref().is_some_and(expr_contains_aggregate_or_window)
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
