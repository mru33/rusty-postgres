//! Query analysis: turn a raw [`rusty_sql::ast`] statement into a resolved
//! [`Query`].
//!
//! Analysis is the planner's name-resolution pass, mirroring PostgreSQL's
//! `transformStmt`/`parse_analyze`:
//!
//! * every relation in `FROM`/`USING` is looked up in [`rusty_catalog`] through
//!   `search_path` and becomes a [`RangeTblEntry`];
//! * every column reference becomes a [`Var`] bound to
//!   `(range-table index, attribute number, type OID)`, with `*` expanded and
//!   ambiguity detected;
//! * aliases (including column alias lists) are validated;
//! * `WHERE`/`ON`/`HAVING` must be boolean, `GROUP BY` and `ORDER BY` accept
//!   ordinals and output aliases, and aggregate placement is checked;
//! * literals get types and operands are coerced with [`crate::types`].
//!
//! Errors are [`PlannerError`]s carrying PostgreSQL SQLSTATE codes and, where
//! the AST has a span, a 1-based source position.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::OnceLock;

use rusty_catalog::{
    Catalog, CatalogError, FunctionKind, Oid, PartitionKey, RelKind, Relation,
};
use rusty_funcs::{
    JsonBehaviorKind, JsonFuncKind, JsonRecordKind, RecordField, RecordFieldType, Registry,
    ResolvedJsonOutcome, eval_json_function, resolve_json_outcome,
};
use rusty_sql::Span;
use rusty_sql::ast::{
    self as sql, Alias, ColumnRef, Expr as SqlExpr, ExprKind, FromItem, FromRelation, FunctionArg,
    FunctionArgError, Ident as SqlIdent, InsertSource as SqlInsertSource, JoinConstraint,
    JoinKind, ObjectName, SelectBody, SelectItem, SelectItemKind, SelectStmt, Statement,
    TypeName, resolve_function_arguments,
};
use rusty_types::datum::Datum;
use rusty_types::json::JsonValue;
use rusty_types::jsonb::Jsonb;
use rusty_types::jsonpath::JsonPath;
use rusty_types::oid::{
    OID_BIT, OID_BOOL, OID_BYTEA, OID_CIDR, OID_DATE, OID_DATEMULTIRANGE, OID_DATERANGE,
    OID_FLOAT4, OID_FLOAT8, OID_INET, OID_INT2, OID_INT4, OID_INT4MULTIRANGE, OID_INT4RANGE,
    OID_INT8, OID_INT8MULTIRANGE, OID_INT8RANGE, OID_INTERVAL, OID_INVALID, OID_JSON, OID_JSONB,
    OID_JSONPATH, OID_MACADDR, OID_MACADDR8, OID_MONEY, OID_NAME, OID_NUMERIC, OID_NUMMULTIRANGE,
    OID_NUMRANGE, OID_OID, OID_PG_LSN, OID_REGCLASS, OID_REGCOLLATION, OID_REGCONFIG,
    OID_REGDICTIONARY, OID_REGNAMESPACE, OID_REGOPER, OID_REGOPERATOR, OID_REGPROC,
    OID_REGPROCEDURE, OID_REGROLE, OID_REGTYPE, OID_TEXT, OID_TIME, OID_TIMESTAMP,
    OID_TIMESTAMPTZ, OID_TIMETZ, OID_TSMULTIRANGE, OID_TSQUERY, OID_TSRANGE, OID_TSTZRANGE,
    OID_TSVECTOR, OID_UUID, OID_VARBIT, OID_XID8, OID_XML,
};

use crate::error::{PlannerError, SqlState};
use crate::query::{
    AggregateExpr, AnyAllQuantifier, Assignment, BoolOp, Const, ConstValue, CreateColumn,
    CreateDomainQuery, CreateIndexColumn, CreateIndexQuery, CreateSchemaQuery, CreateSequenceQuery,
    CreateTableQuery, CreateTypeQuery, CreateViewQuery, DeleteQuery, DropObjectKind,
    DropObjectQuery, DropTarget, Expr, InsertQuery, InsertSource, JoinNode, JoinTree, JoinType,
    JsonBehaviorExpr, JsonRecordCall, MergeActionPlan, MergeQuery, MergeWhenPlan,
    OnConflictAction, OnConflictPlan,
    OnConflictTarget, OpKind, Param, Query, RangeTblEntry, ResolvedColumn, SelectQuery,
    SortGroupClause, TargetEntry, TruncateQuery, TruncateTarget, UnaryKind, UpdateQuery, Var,
    WindowFrame, WindowFrameBound, WindowFrameExclusion, WindowFrameMode, WindowFuncExpr,
};
use crate::types::{
    OID_BPCHAR, OID_UNKNOWN, OID_VARCHAR, coerce_pair, coerce_to, common_type, type_name,
};

/// Parses and analyzes one standalone SQL expression against a single
/// range-table entry.
///
/// This resolves raw catalog texts such as index expression columns
/// (`indexprs`) and partial-index predicates (`indpred`) into planner
/// expressions that can be matched structurally against query expressions.
///
/// # Errors
///
/// Returns [`PlannerError::Syntax`] when `text` does not parse as a single
/// expression, and any analysis error for unresolved columns or types.
pub fn analyze_index_expression(
    catalog: &Catalog,
    rte: &RangeTblEntry,
    text: &str,
) -> Result<Expr, PlannerError> {
    let statements =
        rusty_sql::parse_sql(&format!("SELECT {text}")).map_err(|error| PlannerError::Syntax {
            message: format!("invalid index metadata \"{text}\": {}", error.message),
            position: Some(error.position + 1),
        })?;
    let Some(Statement::Select(select)) = statements.first() else {
        return Err(PlannerError::syntax(format!(
            "invalid index metadata \"{text}\": expected a SELECT expression"
        )));
    };
    let SelectBody::Simple(simple) = &select.body else {
        return Err(PlannerError::syntax(format!(
            "invalid index metadata \"{text}\": expected a simple expression"
        )));
    };
    let Some(SelectItem {
        kind: SelectItemKind::Expr(expr),
        ..
    }) = simple.targets.first()
    else {
        return Err(PlannerError::syntax(format!(
            "invalid index metadata \"{text}\": expected an expression"
        )));
    };
    let ctx = Ctx::new(catalog, std::slice::from_ref(rte), &[]);
    let ctx = ctx.in_clause_no_windows(Clause::IndexExpression);
    analyze_expr(expr, &ctx, false)
}

/// Analyzes one parsed statement against `catalog`.
///
/// `EXPLAIN` wrappers are analyzed through to the statement they explain.
///
/// # Errors
///
/// Returns a [`PlannerError`] for unresolved names, ambiguous references,
/// type mismatches, grouping violations or unsupported constructs.
pub fn analyze(catalog: &Catalog, statement: &Statement) -> Result<Query, PlannerError> {
    let query = match statement {
        Statement::Select(select) => {
            let mut query = analyze_select(catalog, select)?;
            resolve_unknown_outputs(&mut query);
            Query::Select(query)
        }
        Statement::Insert(insert) => Query::Insert(analyze_insert(catalog, insert)?),
        Statement::Update(update) => Query::Update(analyze_update(catalog, update)?),
        Statement::Delete(delete) => Query::Delete(analyze_delete(catalog, delete)?),
        Statement::Merge(merge) => Query::Merge(analyze_merge(catalog, merge)?),
        Statement::CreateTable(create) => {
            Query::CreateTable(analyze_create_table(catalog, create)?)
        }
        Statement::CreateSchema(create) => {
            Query::CreateSchema(analyze_create_schema(catalog, create)?)
        }
        Statement::CreateView(create) => Query::CreateView(analyze_create_view(catalog, create)?),
        Statement::CreateIndex(create) => Query::CreateIndex(analyze_create_index(catalog, create)?),
        Statement::CreateSequence(create) => {
            Query::CreateSequence(analyze_create_sequence(catalog, create)?)
        }
        Statement::CreateType(create) => Query::CreateType(analyze_create_type(catalog, create)?),
        Statement::CreateDomain(create) => {
            Query::CreateDomain(analyze_create_domain(catalog, create)?)
        }
        Statement::Drop(drop) => Query::DropObject(analyze_drop(catalog, drop)?),
        Statement::Truncate(truncate) => Query::Truncate(analyze_truncate(catalog, truncate)?),
        Statement::Explain(explain) => return analyze(catalog, &explain.statement),
        Statement::Empty(span) => {
            return Err(PlannerError::Syntax {
                message: "empty statement".to_owned(),
                position: position(*span),
            });
        }
        other => {
            return Err(PlannerError::Unsupported {
                feature: format!("planning {} statements", statement_type_name(other)),
                position: position(other.span()),
            });
        }
    };
    let outcome = crate::rewrite::rewrite(query)?;
    Ok(outcome.query)
}

/// Resolves the output name of an expression, as PostgreSQL's
/// `FigureColname` does: a scalar subquery takes the name of its first output
/// column.
fn expression_output_name(expr: &Expr) -> String {
    match expr {
        Expr::Var(var) => var.name.clone(),
        Expr::Func { name, .. } => match name.as_str() {
            "json_array_from_array" | "json_array_from_array_absent_on_null" => {
                "json_array".to_owned()
            }
            "json_arrayagg_strict" => "json_arrayagg".to_owned(),
            "json_objectagg_strict" => "json_objectagg".to_owned(),
            "json_object_absent_on_null" | "json_object_absent_on_null_without_unique_keys" => {
                "json_object".to_owned()
            }
            _ => name.clone(),
        },
        Expr::JsonFunction { kind, .. } => kind.sql_name().to_owned(),
        Expr::JsonRecord { call, .. } => call.kind.function_name(call.is_jsonb).to_owned(),
        Expr::Aggregate(aggregate) => aggregate.name.clone(),
        Expr::Cast { expr, .. } => expression_output_name(expr),
        Expr::FieldAccess { field, .. } => field.clone(),
        Expr::ScalarSubquery(query) => query
            .target_list
            .first()
            .map_or_else(|| "?column?".to_owned(), |entry| entry.name.clone()),
        _ => "?column?".to_owned(),
    }
}

/// Parses and analyzes a single SQL string.
///
/// # Errors
///
/// Returns [`PlannerError::Syntax`] for parse errors (with their position) and
/// any error [`analyze`] can return. Multiple statements are rejected.
pub fn analyze_statement(catalog: &Catalog, sql_text: &str) -> Result<Query, PlannerError> {
    let statements = rusty_sql::parse_sql(sql_text).map_err(|error| {
        if mentions_lateral(sql_text, error.position) {
            PlannerError::Unsupported {
                feature: "LATERAL subqueries (the SQL front end does not represent LATERAL)"
                    .to_owned(),
                position: Some(error.position + 1),
            }
        } else {
            PlannerError::Syntax {
                message: error.message,
                position: Some(error.position + 1),
            }
        }
    })?;
    match statements.as_slice() {
        [] => Err(PlannerError::syntax("empty query")),
        [statement] => analyze(catalog, statement),
        _ => Err(PlannerError::syntax(
            "analyze_statement accepts exactly one statement",
        )),
    }
}

/// Returns `true` when a parse error at `position` is at or next to the
/// `LATERAL` keyword. This turns the parser's generic syntax error into a
/// precise `0A000` feature error.
fn mentions_lateral(sql_text: &str, position: usize) -> bool {
    let lower = sql_text.to_ascii_lowercase();
    let mut start = 0;
    while let Some(offset) = lower[start..].find("lateral") {
        let found = start + offset;
        if position >= found.saturating_sub(1) && position <= found + "lateral".len() {
            return true;
        }
        start = found + "lateral".len();
    }
    false
}

fn statement_type_name(statement: &Statement) -> &'static str {
    match statement {
        Statement::Select(_) => "SELECT",
        Statement::Insert(_) => "INSERT",
        Statement::Update(_) => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::Merge(_) => "MERGE",
        Statement::CreateTable(_) => "CREATE TABLE",
        Statement::CreateIndex(_) => "CREATE INDEX",
        Statement::Drop(_) => "DROP",
        Statement::AlterTable(_) => "ALTER TABLE",
        Statement::Truncate(_) => "TRUNCATE",
        Statement::Transaction(_) => "transaction control",
        Statement::Set(_) => "SET",
        Statement::Show(_) => "SHOW",
        Statement::Explain(_) => "EXPLAIN",
        Statement::Copy(_) => "COPY",
        Statement::Prepare(_) => "PREPARE",
        Statement::Execute(_) => "EXECUTE",
        Statement::Deallocate(_) => "DEALLOCATE",
        Statement::Vacuum(_) => "VACUUM",
        Statement::Analyze(_) => "ANALYZE",
        Statement::Comment(_) => "COMMENT",
        Statement::Empty(_) => "empty",
        #[allow(unreachable_patterns)]
        _ => "unsupported statement",
    }
}

/// Converts a span to a 1-based character position.
fn position(span: Span) -> Option<usize> {
    Some(span.start.saturating_add(1))
}

// ---------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------

/// Renders an identifier for catalog lookup: quoted identifiers keep their
/// case, unquoted ones are already folded by the parser and are borrowed
/// without copying.
fn lookup_name(ident: &SqlIdent) -> Cow<'_, str> {
    if ident.quoted {
        Cow::Owned(format!("\"{}\"", ident.value.replace('"', "\"\"")))
    } else {
        Cow::Borrowed(ident.value.as_str())
    }
}

/// Renders a possibly qualified name for error messages.
fn object_display(name: &ObjectName) -> String {
    name.parts
        .iter()
        .map(|part| part.value.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

fn resolve_relation<'a>(
    catalog: &'a Catalog,
    name: &ObjectName,
) -> Result<&'a Relation, PlannerError> {
    match name.parts.len() {
        1 => catalog.relation(&lookup_name(&name.parts[0])).map_err(|_| {
            PlannerError::UndefinedTable {
                name: object_display(name),
                position: position(name.span),
            }
        }),
        2 => {
            let namespace = catalog
                .namespace(&lookup_name(&name.parts[0]))
                .map_err(|_| PlannerError::UndefinedTable {
                    name: object_display(name),
                    position: position(name.span),
                })?;
            catalog
                .relation_in(namespace.oid, &lookup_name(&name.parts[1]))
                .map_err(|_| PlannerError::UndefinedTable {
                    name: object_display(name),
                    position: position(name.span),
                })
        }
        _ => Err(PlannerError::Syntax {
            message: "improper qualified name (too many dotted names)".to_owned(),
            position: position(name.span),
        }),
    }
}

fn base_rte(
    catalog: &Catalog,
    relation: &Relation,
    rte_index: usize,
) -> Result<RangeTblEntry, PlannerError> {
    let namespace = catalog
        .namespace_by_oid(relation.namespace)
        .map_err(|error| catalog_error(error, None))?;
    if matches!(relation.relkind, RelKind::Index | RelKind::PartitionedIndex) {
        return Err(PlannerError::Unsupported {
            feature: format!("scanning index relation \"{}\"", relation.name),
            position: None,
        });
    }
    let columns = relation
        .visible_attributes()
        .map(|attribute| ResolvedColumn {
            name: attribute.name.clone(),
            attnum: attribute.attnum,
            type_oid: attribute.type_oid.value(),
            not_null: attribute.not_null,
            hidden_from_star: false,
        })
        .collect();
    Ok(RangeTblEntry {
        rte_index,
        alias: relation.name.clone(),
        relation_name: relation.name.clone(),
        namespace_name: namespace.name.clone(),
        relation_oid: relation.oid,
        relkind: relation.relkind,
        columns,
        subquery: None,
        cte: None,
        function: None,
    })
}

fn apply_alias(rte: &mut RangeTblEntry, alias: &Alias) -> Result<(), PlannerError> {
    rte.alias = alias.name.value.clone();
    if !alias.columns.is_empty() {
        let visible = rte
            .columns
            .iter()
            .filter(|column| !column.hidden_from_star)
            .count();
        if alias.columns.len() != visible {
            return Err(PlannerError::InvalidColumnReference {
                message: format!(
                    "table \"{}\" has {} columns available but {} columns specified",
                    alias.name.value,
                    visible,
                    alias.columns.len()
                ),
                position: position(alias.span),
            });
        }
        let mut names = alias.columns.iter();
        for column in rte
            .columns
            .iter_mut()
            .filter(|column| !column.hidden_from_star)
        {
            if let Some(name) = names.next() {
                column.name = name.value.clone();
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Inheritance and partitioning
// ---------------------------------------------------------------------------

/// Builds the range-table entry of a relation whose inheritance tree is
/// scanned: a `UNION ALL` of one branch per relation that owns storage.
///
/// The branch target lists expose the parent's columns (by attribute number,
/// falling back to name) and a hidden `tableoid` column, so references written
/// against the parent resolve as if it were a single relation.
fn expand_inheritance(
    catalog: &Catalog,
    parent: &Relation,
    rte_index: usize,
) -> Result<RangeTblEntry, PlannerError> {
    let mut branches = Vec::new();
    for oid in catalog.inheritance_tree(parent.oid) {
        let Ok(relation) = catalog.relation_by_oid(oid) else {
            continue;
        };
        if matches!(
            relation.relkind,
            RelKind::Table | RelKind::MaterializedView | RelKind::ForeignTable
        ) {
            branches.push(branch_query(catalog, parent, relation)?);
        }
    }
    let target_list = parent_target_list(parent);
    let query = if branches.is_empty() {
        empty_query(parent)
    } else {
        combine_branches(branches, &target_list)
    };
    let namespace = catalog
        .namespace_by_oid(parent.namespace)
        .map_err(|error| catalog_error(error, None))?;
    let columns = parent_rte_columns(&target_list);
    Ok(RangeTblEntry {
        rte_index,
        alias: parent.name.clone(),
        relation_name: parent.name.clone(),
        namespace_name: namespace.name.clone(),
        relation_oid: parent.oid,
        relkind: parent.relkind,
        columns,
        subquery: Some(Box::new(query)),
        cte: None,
        function: None,
    })
}

/// Builds the entry of a partitioned relation scanned with `ONLY`: it has no
/// storage, so the scan is an empty one-row query filtered out.
fn empty_relation_rte(
    catalog: &Catalog,
    relation: &Relation,
    rte_index: usize,
) -> Result<RangeTblEntry, PlannerError> {
    let namespace = catalog
        .namespace_by_oid(relation.namespace)
        .map_err(|error| catalog_error(error, None))?;
    let target_list = parent_target_list(relation);
    Ok(RangeTblEntry {
        rte_index,
        alias: relation.name.clone(),
        relation_name: relation.name.clone(),
        namespace_name: namespace.name.clone(),
        relation_oid: relation.oid,
        relkind: relation.relkind,
        columns: parent_rte_columns(&target_list),
        subquery: Some(Box::new(empty_query(relation))),
        cte: None,
        function: None,
    })
}

fn parent_target_list(parent: &Relation) -> Vec<TargetEntry> {
    parent
        .visible_attributes()
        .enumerate()
        .map(|(offset, attribute)| TargetEntry {
            resno: offset + 1,
            name: attribute.name.clone(),
            expr: Expr::Const(Const {
                value: ConstValue::Null,
                const_type: attribute.type_oid.value(),
            }),
        })
        .collect()
}

fn parent_rte_columns(target_list: &[TargetEntry]) -> Vec<ResolvedColumn> {
    target_list
        .iter()
        .enumerate()
        .map(|(offset, entry)| ResolvedColumn {
            name: entry.name.clone(),
            attnum: i16::try_from(offset + 1).unwrap_or(i16::MAX),
            type_oid: entry.type_oid(),
            not_null: false,
            hidden_from_star: entry.name == "tableoid",
        })
        .collect()
}

/// A one-row query with a false filter, used for relations without storage.
fn empty_query(relation: &Relation) -> SelectQuery {
    let mut target_list = parent_target_list(relation);
    target_list.push(TargetEntry {
        resno: target_list.len() + 1,
        name: "tableoid".to_owned(),
        expr: Expr::Const(Const {
            value: ConstValue::Number(relation.oid.value().to_string()),
            const_type: OID_OID,
        }),
    });
    SelectQuery {
        rtable: Vec::new(),
        jointree: JoinTree::Empty,
        target_list,
        where_clause: Some(Expr::Const(Const {
            value: ConstValue::Boolean(false),
            const_type: OID_BOOL,
        })),
        group_by: Vec::new(),
        grouping_sets: Vec::new(),
        having: None,
        sort_clause: Vec::new(),
        limit: None,
        offset: None,
        distinct: false,
        distinct_on: Vec::new(),
        set_op: None,
        values: None,
        ctes: Vec::new(),
    }
}

/// One `SELECT parent_columns, tableoid FROM ONLY child` branch.
fn branch_query(
    catalog: &Catalog,
    parent: &Relation,
    child: &Relation,
) -> Result<SelectQuery, PlannerError> {
    let child_rte = base_rte(catalog, child, 1)?;
    let mut target_list = Vec::new();
    for attribute in parent.visible_attributes() {
        let child_column = child
            .columns
            .iter()
            .find(|column| !column.dropped && column.attnum == attribute.attnum)
            .or_else(|| {
                child
                    .columns
                    .iter()
                    .find(|column| !column.dropped && column.name == attribute.name)
            });
        let expr = match child_column {
            Some(column) => {
                let var = Expr::Var(Var {
                    varno: 1,
                    varattno: column.attnum,
                    relation: child.name.clone(),
                    name: attribute.name.clone(),
                    var_type: column.type_oid.value(),
                    varlevelsup: 0,
                });
                if column.type_oid == attribute.type_oid {
                    var
                } else {
                    coerce_to(var, attribute.type_oid.value(), None)?
                }
            }
            None => Expr::Const(Const {
                value: ConstValue::Null,
                const_type: attribute.type_oid.value(),
            }),
        };
        target_list.push(TargetEntry {
            resno: target_list.len() + 1,
            name: attribute.name.clone(),
            expr,
        });
    }
    target_list.push(TargetEntry {
        resno: target_list.len() + 1,
        name: "tableoid".to_owned(),
        expr: Expr::Const(Const {
            value: ConstValue::Number(child.oid.value().to_string()),
            const_type: OID_OID,
        }),
    });
    Ok(SelectQuery {
        rtable: vec![child_rte],
        jointree: JoinTree::RangeTblRef(1),
        target_list,
        where_clause: None,
        group_by: Vec::new(),
        grouping_sets: Vec::new(),
        having: None,
        sort_clause: Vec::new(),
        limit: None,
        offset: None,
        distinct: false,
        distinct_on: Vec::new(),
        set_op: None,
        values: None,
        ctes: Vec::new(),
    })
}

/// Folds branches into a left-deep `UNION ALL`.
fn combine_branches(branches: Vec<SelectQuery>, target_list: &[TargetEntry]) -> SelectQuery {
    let mut branches = branches.into_iter();
    let Some(first) = branches.next() else {
        return SelectQuery {
            rtable: Vec::new(),
            jointree: JoinTree::Empty,
            target_list: target_list.to_vec(),
            where_clause: None,
            group_by: Vec::new(),
            grouping_sets: Vec::new(),
            having: None,
            sort_clause: Vec::new(),
            limit: None,
            offset: None,
            distinct: false,
            distinct_on: Vec::new(),
            set_op: None,
            values: None,
            ctes: Vec::new(),
        };
    };
    let mut combined = first;
    for branch in branches {
        let target = target_list.to_vec();
        combined = SelectQuery {
            rtable: Vec::new(),
            jointree: JoinTree::Empty,
            target_list: target.clone(),
            where_clause: None,
            group_by: Vec::new(),
            grouping_sets: Vec::new(),
            having: None,
            sort_clause: Vec::new(),
            limit: None,
            offset: None,
            distinct: false,
            distinct_on: Vec::new(),
            set_op: Some(Box::new(crate::query::SetOperation {
                op: crate::query::SetOperationKind::Union,
                all: true,
                left: Box::new(combined),
                right: Box::new(branch),
                target_list: target,
            })),
            values: None,
            ctes: Vec::new(),
        };
    }
    combined
}

/// Returns the query branches of an inheritance entry.
fn inheritance_branches(query: &SelectQuery) -> Vec<SelectQuery> {
    match &query.set_op {
        Some(set_op) => {
            let mut branches = inheritance_branches(&set_op.left);
            branches.extend(inheritance_branches(&set_op.right));
            branches
        }
        None => vec![query.clone()],
    }
}

/// Pushes predicates that reference only an inheritance parent into its
/// branches, then drops branches whose partition bound cannot match.
fn prune_inheritance(
    catalog: &Catalog,
    rtable: &mut [RangeTblEntry],
    where_clause: &Option<Expr>,
) -> Result<(), PlannerError> {
    let Some(where_clause) = where_clause else {
        return Ok(());
    };
    let mut conjuncts = Vec::new();
    flatten_conjuncts(where_clause, &mut conjuncts);
    for rte in rtable.iter_mut() {
        if rte.subquery.is_none() || rte.relation_oid == Oid::INVALID {
            continue;
        }
        let Some(query) = rte.subquery.as_deref() else {
            continue;
        };
        if query.rtable.is_empty() {
            continue;
        }
        let index = rte.rte_index;
        let pushable: Vec<Expr> = conjuncts
            .iter()
            .filter(|conjunct| references_only(conjunct, index))
            .map(|conjunct| (*conjunct).clone())
            .collect();
        let mut branches = inheritance_branches(query);
        for branch in &mut branches {
            let Some(branch_rte) = branch.rtable.first().cloned() else {
                continue;
            };
            for conjunct in &pushable {
                if let Some(remapped) = remap_to_branch(conjunct, rte, &branch_rte) {
                    branch.where_clause = Some(match branch.where_clause.take() {
                        Some(existing) => Expr::Bool {
                            op: BoolOp::And,
                            args: vec![existing, remapped],
                        },
                        None => remapped,
                    });
                }
            }
            if !branch_may_match(catalog, &branch) {
                branch.where_clause = Some(Expr::Const(Const {
                    value: ConstValue::Boolean(false),
                    const_type: OID_BOOL,
                }));
                branch.jointree = JoinTree::Empty;
                branch.rtable.clear();
            }
        }
        let target_list: Vec<TargetEntry> = rte
            .columns
            .iter()
            .enumerate()
            .map(|(offset, column)| TargetEntry {
                resno: offset + 1,
                name: column.name.clone(),
                expr: Expr::Const(Const {
                    value: ConstValue::Null,
                    const_type: column.type_oid,
                }),
            })
            .collect();
        rte.subquery = Some(Box::new(combine_branches(branches, &target_list)));
    }
    Ok(())
}

fn flatten_conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::Bool {
            op: BoolOp::And,
            args,
        } => {
            for arg in args {
                flatten_conjuncts(arg, out);
            }
        }
        other => out.push(other),
    }
}

/// Returns `true` when every column reference is a level-0 reference to
/// `index` and the expression contains no subquery or aggregate.
fn references_only(expr: &Expr, index: usize) -> bool {
    if contains_subquery(expr) || expr.contains_aggregate() {
        return false;
    }
    let mut vars = Vec::new();
    expr.collect_vars(&mut vars);
    !vars.is_empty()
        && vars
            .iter()
            .all(|var| var.varno == index && var.varlevelsup == 0)
}

fn contains_subquery(expr: &Expr) -> bool {
    match expr {
        Expr::ScalarSubquery(_)
        | Expr::ArraySubquery(_)
        | Expr::Exists(_)
        | Expr::InSubquery { .. } => true,
        Expr::AnyAllSubquery { .. } => true,
        Expr::Op { left, right, .. } => contains_subquery(left) || contains_subquery(right),
        Expr::Unary { expr, .. }
        | Expr::Not(expr)
        | Expr::IsNull { expr, .. }
        | Expr::IsBool { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::FieldAccess { expr, .. } => contains_subquery(expr),
        Expr::IsDistinctFrom { left, right, .. } => {
            contains_subquery(left) || contains_subquery(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => contains_subquery(expr) || contains_subquery(low) || contains_subquery(high),
        Expr::InList { expr, list, .. } => {
            contains_subquery(expr) || list.iter().any(contains_subquery)
        }
        Expr::Subscript {
            expr, lower, upper, ..
        } => {
            contains_subquery(expr)
                || lower.as_deref().is_some_and(contains_subquery)
                || upper.as_deref().is_some_and(contains_subquery)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            contains_subquery(expr)
                || contains_subquery(pattern)
                || escape.as_deref().is_some_and(contains_subquery)
        }
        Expr::Bool { args, .. }
        | Expr::Row(args)
        | Expr::Composite { fields: args, .. }
        | Expr::Greatest { args, .. }
        | Expr::Least { args, .. }
        | Expr::Coalesce { args, .. }
        | Expr::Func { args, .. } => args.iter().any(contains_subquery),
        Expr::Aggregate(aggregate) => {
            aggregate.args.iter().any(contains_subquery)
                || aggregate
                    .filter
                    .as_deref()
                    .is_some_and(contains_subquery)
                || aggregate
                    .order_by
                    .iter()
                    .any(|clause| contains_subquery(&clause.expr))
        }
        Expr::Case {
            operand,
            whens,
            else_result,
            ..
        } => {
            operand.as_deref().is_some_and(contains_subquery)
                || whens
                    .iter()
                    .any(|(when, then)| contains_subquery(when) || contains_subquery(then))
                || else_result.as_deref().is_some_and(contains_subquery)
        }
        Expr::NullIf { left, right, .. } => contains_subquery(left) || contains_subquery(right),
        Expr::Array { elements, .. } => elements.iter().any(contains_subquery),
        Expr::AnyAllArray { left, array, .. } => {
            contains_subquery(left) || contains_subquery(array)
        }
        Expr::WindowFunc(window) => window.expressions().into_iter().any(contains_subquery),
        Expr::Grouping { args, .. } => args.iter().any(contains_subquery),
        Expr::JsonFunction {
            context,
            path,
            on_empty,
            on_error,
            ..
        } => {
            contains_subquery(context)
                || contains_subquery(path)
                || on_empty
                    .as_ref()
                    .and_then(|behavior| behavior.expr.as_deref())
                    .is_some_and(contains_subquery)
                || on_error
                    .as_ref()
                    .and_then(|behavior| behavior.expr.as_deref())
                    .is_some_and(contains_subquery)
        }
        Expr::JsonRecord { call, .. } => {
            call.base
                .as_deref()
                .is_some_and(contains_subquery)
                || contains_subquery(&call.json)
        }
        Expr::Var(_) | Expr::Const(_) | Expr::Param(_) | Expr::Default => false,
    }
}

/// Rewrites a parent-level predicate so its column references point at the
/// branch relation with the same column name.
fn remap_to_branch(expr: &Expr, parent: &RangeTblEntry, branch: &RangeTblEntry) -> Option<Expr> {
    match expr {
        Expr::Var(var) => {
            let offset = usize::try_from(var.varattno.checked_sub(1)?).ok()?;
            let parent_column = parent.columns.get(offset)?;
            let branch_column = branch.column(&parent_column.name)?;
            Some(Expr::Var(Var {
                varno: branch.rte_index,
                varattno: branch_column.attnum,
                relation: branch.alias.clone(),
                name: branch_column.name.clone(),
                var_type: branch_column.type_oid,
                varlevelsup: 0,
            }))
        }
        Expr::Op {
            op,
            left,
            right,
            result_type,
        } => Some(Expr::Op {
            op: *op,
            left: Box::new(remap_to_branch(left, parent, branch)?),
            right: Box::new(remap_to_branch(right, parent, branch)?),
            result_type: *result_type,
        }),
        Expr::Unary {
            op,
            expr,
            result_type,
        } => Some(Expr::Unary {
            op: *op,
            expr: Box::new(remap_to_branch(expr, parent, branch)?),
            result_type: *result_type,
        }),
        Expr::Bool { op, args } => {
            let args = args
                .iter()
                .map(|arg| remap_to_branch(arg, parent, branch))
                .collect::<Option<Vec<_>>>()?;
            Some(Expr::Bool { op: *op, args })
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
            symmetric,
        } => Some(Expr::Between {
            expr: Box::new(remap_to_branch(expr, parent, branch)?),
            low: Box::new(remap_to_branch(low, parent, branch)?),
            high: Box::new(remap_to_branch(high, parent, branch)?),
            negated: *negated,
            symmetric: *symmetric,
        }),
        Expr::InList {
            expr,
            list,
            negated,
        } => Some(Expr::InList {
            expr: Box::new(remap_to_branch(expr, parent, branch)?),
            list: list
                .iter()
                .map(|item| remap_to_branch(item, parent, branch))
                .collect::<Option<Vec<_>>>()?,
            negated: *negated,
        }),
        Expr::Cast {
            expr,
            target_type,
            typmod,
        } => Some(Expr::Cast {
            expr: Box::new(remap_to_branch(expr, parent, branch)?),
            target_type: *target_type,
            typmod: *typmod,
        }),
        Expr::IsNull { expr, negated } => Some(Expr::IsNull {
            expr: Box::new(remap_to_branch(expr, parent, branch)?),
            negated: *negated,
        }),
        Expr::Const(constant) => Some(Expr::Const(constant.clone())),
        _ => None,
    }
}

/// A per-key-column summary of the equality and range predicates that apply
/// to one branch.
#[derive(Default)]
struct KeyConstraints {
    equal: Vec<Option<String>>,
    lower: Vec<Option<(String, bool)>>,
    upper: Vec<Option<(String, bool)>>,
    impossible: bool,
}

impl KeyConstraints {
    fn ensure(&mut self, index: usize) {
        if self.equal.len() <= index {
            self.equal.resize(index + 1, None);
            self.lower.resize(index + 1, None);
            self.upper.resize(index + 1, None);
        }
    }
}

/// Returns `false` when the branch's predicates cannot match its partition
/// bound (or its own predicates contradict each other).
fn branch_may_match(catalog: &Catalog, branch: &SelectQuery) -> bool {
    let Some(rte) = branch.rtable.first() else {
        return true;
    };
    let Ok(relation) = catalog.relation_by_oid(rte.relation_oid) else {
        return true;
    };
    let Some(bound) = relation.partition_bound.as_ref() else {
        return true;
    };
    let Some(parent_key) = relation
        .parents
        .first()
        .and_then(|parent| catalog.partition_root(*parent))
        .and_then(|root| root.partition_key.clone())
    else {
        return true;
    };
    let mut constraints = KeyConstraints::default();
    if let Some(where_clause) = &branch.where_clause {
        collect_key_constraints(where_clause, rte, &parent_key, &mut constraints);
    }
    if constraints.impossible {
        return false;
    }
    bound_may_match(bound, &parent_key, &constraints)
}

fn collect_key_constraints(
    expr: &Expr,
    rte: &RangeTblEntry,
    key: &PartitionKey,
    constraints: &mut KeyConstraints,
) {
    let mut conjuncts = Vec::new();
    flatten_conjuncts(expr, &mut conjuncts);
    for conjunct in conjuncts {
        let Expr::Op {
            op, left, right, ..
        } = conjunct
        else {
            continue;
        };
        let (var, constant, flipped) = match (left.as_ref(), right.as_ref()) {
            (Expr::Var(var), constant) => (var, constant, false),
            (constant, Expr::Var(var)) => (var, constant, true),
            _ => continue,
        };
        if var.varno != rte.rte_index {
            continue;
        }
        let Some(index) = key
            .columns
            .iter()
            .position(|column| column.attnum == var.varattno)
        else {
            continue;
        };
        let Some(text) = constant_text(constant) else {
            continue;
        };
        constraints.ensure(index);
        let op = if flipped { flip_op(*op) } else { *op };
        match op {
            OpKind::Eq => {
                if let Some(existing) = &constraints.equal[index]
                    && existing != &text
                {
                    constraints.impossible = true;
                }
                constraints.equal[index] = Some(text);
            }
            OpKind::Lt => set_upper(constraints, index, text, false),
            OpKind::LtEq => set_upper(constraints, index, text, true),
            OpKind::Gt => set_lower(constraints, index, text, false),
            OpKind::GtEq => set_lower(constraints, index, text, true),
            _ => {}
        }
    }
}

fn flip_op(op: OpKind) -> OpKind {
    match op {
        OpKind::Lt => OpKind::Gt,
        OpKind::LtEq => OpKind::GtEq,
        OpKind::Gt => OpKind::Lt,
        OpKind::GtEq => OpKind::LtEq,
        other => other,
    }
}

fn set_lower(constraints: &mut KeyConstraints, index: usize, text: String, inclusive: bool) {
    match &constraints.lower[index] {
        Some((existing, existing_inclusive)) => match compare_text(&text, existing) {
            std::cmp::Ordering::Greater => {
                constraints.lower[index] = Some((text, inclusive));
            }
            std::cmp::Ordering::Equal if !inclusive && *existing_inclusive => {
                constraints.lower[index] = Some((text, inclusive));
            }
            _ => {}
        },
        None => constraints.lower[index] = Some((text, inclusive)),
    }
}

fn set_upper(constraints: &mut KeyConstraints, index: usize, text: String, inclusive: bool) {
    match &constraints.upper[index] {
        Some((existing, existing_inclusive)) => match compare_text(&text, existing) {
            std::cmp::Ordering::Less => {
                constraints.upper[index] = Some((text, inclusive));
            }
            std::cmp::Ordering::Equal if !inclusive && *existing_inclusive => {
                constraints.upper[index] = Some((text, inclusive));
            }
            _ => {}
        },
        None => constraints.upper[index] = Some((text, inclusive)),
    }
}

/// Extracts the literal text of a constant operand.
fn constant_text(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Const(constant) => match &constant.value {
            ConstValue::String(value) | ConstValue::Number(value) => Some(value.clone()),
            ConstValue::Boolean(value) => Some(value.to_string()),
            ConstValue::Null => None,
        },
        Expr::Cast { expr, .. } => constant_text(expr),
        _ => None,
    }
}

/// Compares two bound texts.
///
/// Values that both parse as numbers compare numerically; everything else
/// compares lexicographically, which is the right order for the ISO date and
/// timestamp forms as well as for text.
fn compare_text(left: &str, right: &str) -> std::cmp::Ordering {
    match (left.parse::<f64>(), right.parse::<f64>()) {
        (Ok(left), Ok(right)) => left
            .partial_cmp(&right)
            .unwrap_or(std::cmp::Ordering::Equal),
        _ => left.cmp(right),
    }
}

fn bound_may_match(
    bound: &rusty_catalog::PartitionBound,
    key: &PartitionKey,
    constraints: &KeyConstraints,
) -> bool {
    use rusty_catalog::PartitionBound;
    match bound {
        PartitionBound::Range { from, to } => {
            for index in 0..key.columns.len() {
                let lower = from.get(index);
                let upper = to.get(index);
                if let Some(value) = constraints.equal.get(index).and_then(Option::as_ref) {
                    if let Some(lower) = lower.and_then(bound_lower) {
                        if compare_text(value, &lower) == std::cmp::Ordering::Less {
                            return false;
                        }
                    }
                    if let Some(upper) = upper.and_then(bound_upper) {
                        if compare_text(value, &upper) != std::cmp::Ordering::Less {
                            return false;
                        }
                    }
                }
                if let Some((value, _)) = constraints.lower.get(index).and_then(Option::as_ref) {
                    if let Some(upper) = upper.and_then(bound_upper) {
                        if compare_text(&upper, value) != std::cmp::Ordering::Greater {
                            return false;
                        }
                    }
                }
                if let Some((value, _)) = constraints.upper.get(index).and_then(Option::as_ref) {
                    if let Some(lower) = lower.and_then(bound_lower) {
                        if compare_text(&lower, value) == std::cmp::Ordering::Greater {
                            return false;
                        }
                    }
                }
            }
            true
        }
        PartitionBound::List { values } => values.iter().any(|row| {
            row.iter().enumerate().all(|(index, value)| {
                let Some(value) = bound_value_text(value) else {
                    return true;
                };
                if let Some(equal) = constraints.equal.get(index).and_then(Option::as_ref) {
                    return compare_text(&value, equal) == std::cmp::Ordering::Equal;
                }
                if let Some((lower, _)) = constraints.lower.get(index).and_then(Option::as_ref) {
                    if compare_text(&value, lower) == std::cmp::Ordering::Less {
                        return false;
                    }
                }
                if let Some((upper, _)) = constraints.upper.get(index).and_then(Option::as_ref) {
                    if compare_text(&value, upper) == std::cmp::Ordering::Greater {
                        return false;
                    }
                }
                true
            })
        }),
        // Hash bounds are matched at routing time; pruning them would need
        // the exact hash function, so every hash partition is kept.
        PartitionBound::Hash { .. } | PartitionBound::Default => true,
    }
}

fn bound_value_text(value: &rusty_catalog::PartitionBoundValue) -> Option<String> {
    match value {
        rusty_catalog::PartitionBoundValue::Value(text) => Some(text.clone()),
        _ => None,
    }
}

fn bound_lower(value: &rusty_catalog::PartitionBoundValue) -> Option<String> {
    match value {
        rusty_catalog::PartitionBoundValue::MinValue => Some(f64::NEG_INFINITY.to_string()),
        rusty_catalog::PartitionBoundValue::MaxValue => None,
        other => bound_value_text(other),
    }
}

fn bound_upper(value: &rusty_catalog::PartitionBoundValue) -> Option<String> {
    match value {
        rusty_catalog::PartitionBoundValue::MaxValue => Some(f64::INFINITY.to_string()),
        rusty_catalog::PartitionBoundValue::MinValue => None,
        other => bound_value_text(other),
    }
}

fn push_rte(
    rtable: &mut Vec<RangeTblEntry>,
    rte: RangeTblEntry,
    position: Option<usize>,
) -> Result<(), PlannerError> {
    if rtable.iter().any(|existing| existing.alias == rte.alias) {
        return Err(PlannerError::DuplicateAlias {
            name: rte.alias,
            position,
        });
    }
    rtable.push(rte);
    Ok(())
}

fn catalog_error(error: CatalogError, position: Option<usize>) -> PlannerError {
    match error {
        CatalogError::NotFound(what) => PlannerError::UndefinedTable {
            name: what,
            position,
        },
        CatalogError::InvalidName(what) => PlannerError::Syntax {
            message: format!("invalid identifier: {what}"),
            position,
        },
        other => PlannerError::Syntax {
            message: other.to_string(),
            position,
        },
    }
}

// ---------------------------------------------------------------------------
// FROM
// ---------------------------------------------------------------------------

fn analyze_from_items(
    catalog: &Catalog,
    items: &[FromItem],
    rtable: &mut Vec<RangeTblEntry>,
    outer: &[&[RangeTblEntry]],
    ctes: &[crate::query::CteQuery],
) -> Result<JoinTree, PlannerError> {
    let mut tree = JoinTree::Empty;
    for item in items {
        let item_tree = analyze_from_item(catalog, item, rtable, outer, ctes)?;
        tree = match tree {
            JoinTree::Empty => item_tree,
            left => JoinTree::Join(Box::new(JoinNode {
                join_type: JoinType::Cross,
                left,
                right: item_tree,
                quals: Vec::new(),
                using_columns: Vec::new(),
            })),
        };
    }
    Ok(tree)
}

fn analyze_from_item(
    catalog: &Catalog,
    item: &FromItem,
    rtable: &mut Vec<RangeTblEntry>,
    outer: &[&[RangeTblEntry]],
    ctes: &[crate::query::CteQuery],
) -> Result<JoinTree, PlannerError> {
    let mut tree = analyze_from_relation(catalog, &item.relation, rtable, outer, ctes)?;
    for join in &item.joins {
        let right = analyze_from_relation(catalog, &join.relation, rtable, outer, ctes)?;
        let join_type = match join.kind {
            JoinKind::Inner => JoinType::Inner,
            JoinKind::Left => JoinType::Left,
            JoinKind::Right => JoinType::Right,
            JoinKind::Full => JoinType::Full,
            JoinKind::Cross => JoinType::Cross,
        };
        let mut quals = Vec::new();
        let mut using_columns = Vec::new();
        match &join.constraint {
            JoinConstraint::None => {}
            JoinConstraint::On(expr) => {
                let ctx = Ctx::new(catalog, rtable, outer);
                let on_ctx = ctx.in_clause_no_windows(Clause::JoinOn);
                let analyzed = analyze_expr(expr, &on_ctx, false)?;
                quals.push(analyze_boolean(analyzed, expr.span, "JOIN/ON")?);
            }
            JoinConstraint::Using(idents) => {
                let left_indexes = tree.rtes();
                let right_indexes = match &right {
                    JoinTree::RangeTblRef(index) => vec![*index],
                    _ => right.rtes(),
                };
                let mut seen: Vec<String> = Vec::new();
                for ident in idents {
                    if seen.contains(&ident.value) {
                        return Err(PlannerError::Message {
                            sqlstate: SqlState::DuplicateColumn,
                            message: format!(
                                "column \"{}\" appears more than once in USING clause",
                                ident.value
                            ),
                            position: position(ident.span),
                        });
                    }
                    seen.push(ident.value.clone());
                    let left_var =
                        resolve_in_rtes(rtable, &left_indexes, &ident.value, position(ident.span))?;
                    let right_var = resolve_in_rtes(
                        rtable,
                        &right_indexes,
                        &ident.value,
                        position(ident.span),
                    )?;
                    quals.push(Expr::Op {
                        op: OpKind::Eq,
                        left: Box::new(Expr::Var(left_var)),
                        right: Box::new(Expr::Var(right_var)),
                        result_type: OID_BOOL,
                    });
                    using_columns.push(ident.value.clone());
                    let hide_right = !matches!(join_type, JoinType::Right);
                    if hide_right {
                        hide_column(rtable, &right_indexes, &ident.value);
                    } else {
                        hide_column(rtable, &left_indexes, &ident.value);
                    }
                }
            }
        }
        tree = JoinTree::Join(Box::new(JoinNode {
            join_type,
            left: tree,
            right,
            quals,
            using_columns,
        }));
    }
    Ok(tree)
}

fn analyze_from_relation(
    catalog: &Catalog,
    relation: &FromRelation,
    rtable: &mut Vec<RangeTblEntry>,
    outer: &[&[RangeTblEntry]],
    ctes: &[crate::query::CteQuery],
) -> Result<JoinTree, PlannerError> {
    match relation {
        FromRelation::Table { name, alias, only } => {
            if name.parts.len() == 1 {
                if let Some(cte) = ctes.iter().find(|cte| cte.name == name.parts[0].value) {
                    let index = rtable.len() + 1;
                    let mut rte = RangeTblEntry {
                        rte_index: index,
                        alias: cte.name.clone(),
                        relation_name: cte.name.clone(),
                        namespace_name: String::new(),
                        relation_oid: rusty_catalog::Oid::INVALID,
                        relkind: RelKind::Table,
                        columns: cte.columns.clone(),
                        subquery: Some(cte.query.clone()),
                        cte: Some(crate::query::CteRef {
                            index: cte.index,
                            name: cte.name.clone(),
                            materialized: cte.materialized,
                            recursive: cte.recursive,
                            self_reference: cte.seed_only,
                        }),
                        function: None,
                    };
                    if let Some(alias) = alias {
                        apply_alias(&mut rte, alias)?;
                    }
                    sync_subquery_column_names(&mut rte);
                    let position = position(name.span);
                    push_rte(rtable, rte, position)?;
                    return Ok(JoinTree::RangeTblRef(index));
                }
            }
            let relation = resolve_relation(catalog, name)?;
            let index = rtable.len() + 1;
            let mut rte = if *only {
                if relation.is_partitioned() {
                    empty_relation_rte(catalog, relation, index)?
                } else {
                    base_rte(catalog, relation, index)?
                }
            } else if catalog.has_children(relation.oid) {
                expand_inheritance(catalog, relation, index)?
            } else if relation.is_partitioned() {
                empty_relation_rte(catalog, relation, index)?
            } else {
                base_rte(catalog, relation, index)?
            };
            if let Some(alias) = alias {
                apply_alias(&mut rte, alias)?;
            }
            let position = position(name.span);
            push_rte(rtable, rte, position)?;
            Ok(JoinTree::RangeTblRef(index))
        }
        FromRelation::Subquery {
            query,
            lateral,
            alias,
        } => {
            let Some(alias) = alias else {
                return Err(PlannerError::Syntax {
                    message: "subquery in FROM must have an alias".to_owned(),
                    position: position(query.span),
                });
            };
            let subquery = if *lateral {
                let mut levels: Vec<&[RangeTblEntry]> = Vec::with_capacity(outer.len() + 1);
                levels.push(rtable.as_slice());
                levels.extend_from_slice(outer);
                analyze_select_levels(catalog, query, &levels, ctes)?
            } else {
                analyze_select_levels(catalog, query, outer, ctes)?
            };
            let index = rtable.len() + 1;
            let columns: Vec<ResolvedColumn> = subquery
                .target_list
                .iter()
                .enumerate()
                .map(|(offset, entry)| ResolvedColumn {
                    name: entry.name.clone(),
                    attnum: i16::try_from(offset + 1).unwrap_or(i16::MAX),
                    type_oid: entry.type_oid(),
                    not_null: false,
                    hidden_from_star: false,
                })
                .collect();
            let mut rte = RangeTblEntry {
                rte_index: index,
                alias: alias.name.value.clone(),
                relation_name: alias.name.value.clone(),
                namespace_name: String::new(),
                relation_oid: rusty_catalog::Oid::INVALID,
                relkind: RelKind::Table,
                columns,
                subquery: Some(Box::new(subquery)),
                cte: None,
                function: None,
            };
            apply_alias(&mut rte, alias)?;
            sync_subquery_column_names(&mut rte);
            let position = position(alias.span);
            push_rte(rtable, rte, position)?;
            Ok(JoinTree::RangeTblRef(index))
        }
        FromRelation::Function {
            call,
            with_ordinality,
            lateral,
            alias,
        } => analyze_from_functions(
            catalog,
            std::slice::from_ref(call),
            *with_ordinality,
            *lateral,
            alias,
            rtable,
            outer,
            call.span,
        ),
        FromRelation::TableSample {
            relation, alias, ..
        } => {
            let tree = analyze_from_relation(catalog, relation, rtable, outer, ctes)?;
            if let Some(alias) = alias {
                if let JoinTree::RangeTblRef(index) = tree {
                    if let Some(rte) = rtable.iter_mut().find(|rte| rte.rte_index == index) {
                        apply_alias(rte, alias)?;
                    }
                }
            }
            Ok(tree)
        }
        FromRelation::RowsFrom {
            functions,
            with_ordinality,
            lateral,
            alias,
        } => {
            let span = functions
                .first()
                .map_or_else(|| Span::empty(0), |call| call.span);
            analyze_from_functions(
                catalog,
                functions,
                *with_ordinality,
                *lateral,
                alias,
                rtable,
                outer,
                span,
            )
        }
        FromRelation::Join { item, alias } => {
            let tree = analyze_from_item(catalog, item, rtable, outer, ctes)?;
            if let Some(alias) = alias {
                let indexes = tree.rtes();
                if indexes.len() == 1 {
                    if let Some(rte) = rtable.iter_mut().find(|rte| rte.rte_index == indexes[0]) {
                        apply_alias(rte, alias)?;
                    }
                } else {
                    return Err(PlannerError::Unsupported {
                        feature: "aliases on parenthesized multi-table joins".to_owned(),
                        position: position(alias.span),
                    });
                }
            }
            Ok(tree)
        }
    }
}

/// One analyzed set-returning function call in a `FROM` clause.
struct AnalyzedFromFunction {
    /// The function's basename, used as the default column and relation name.
    name: String,
    /// The analyzed argument expressions.
    args: Vec<Expr>,
    /// Declared result type OID.
    result_type: u32,
    /// The constant value, when every argument is constant.
    constant: Option<Datum>,
    /// JSON record conversion when this is one of the record functions.
    record: Option<JsonRecordCall>,
}

/// One evaluated set-returning function call in a `FROM` clause.
struct FromFunctionResult {
    /// The function's basename, used as the default column and relation name.
    name: String,
    /// The output column type OID.
    type_oid: u32,
    /// The values produced, one per output row.
    values: Vec<Datum>,
}

/// Builds the `VALUES`-backed range-table entry for a set of already
/// evaluated constant set-returning function results.
fn from_functions_constant_rte(
    evaluated: Vec<FromFunctionResult>,
    default_alias: String,
    with_ordinality: bool,
    alias: &Option<Alias>,
    rtable: &mut Vec<RangeTblEntry>,
    span: Span,
) -> Result<JoinTree, PlannerError> {
    let mut columns: Vec<(String, u32)> = evaluated
        .iter()
        .map(|function| (function.name.clone(), function.type_oid))
        .collect();
    if with_ordinality {
        columns.push(("ordinality".to_owned(), OID_INT8));
    }
    let row_count = evaluated
        .iter()
        .map(|function| function.values.len())
        .max()
        .unwrap_or(0);
    let mut rows = Vec::with_capacity(row_count);
    for row_index in 0..row_count {
        let mut row = Vec::with_capacity(columns.len());
        for function in &evaluated {
            row.push(
                function
                    .values
                    .get(row_index)
                    .cloned()
                    .unwrap_or(Datum::Null),
            );
        }
        if with_ordinality {
            row.push(Datum::Int8(i64::try_from(row_index + 1).unwrap_or(i64::MAX)));
        }
        rows.push(row);
    }
    let target_list: Vec<TargetEntry> = columns
        .iter()
        .enumerate()
        .map(|(offset, (name, type_oid))| TargetEntry {
            resno: offset + 1,
            name: name.clone(),
            expr: Expr::Var(Var {
                varno: 1,
                varattno: i16::try_from(offset + 1).unwrap_or(i16::MAX),
                relation: String::new(),
                name: name.clone(),
                var_type: *type_oid,
                varlevelsup: 0,
            }),
        })
        .collect();
    let mut value_rows = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut constants = Vec::with_capacity(row.len());
        for (value, (_, type_oid)) in row.iter().zip(&columns) {
            constants.push(datum_to_const_expr(value, *type_oid)?);
        }
        value_rows.push(constants);
    }
    let subquery = SelectQuery {
        rtable: Vec::new(),
        jointree: JoinTree::Empty,
        target_list,
        where_clause: None,
        group_by: Vec::new(),
        grouping_sets: Vec::new(),
        having: None,
        sort_clause: Vec::new(),
        limit: None,
        offset: None,
        distinct: false,
        distinct_on: Vec::new(),
        set_op: None,
        values: Some(value_rows),
        ctes: Vec::new(),
    };
    let index = rtable.len() + 1;
    let resolved_columns: Vec<ResolvedColumn> = columns
        .iter()
        .enumerate()
        .map(|(offset, (name, type_oid))| ResolvedColumn {
            name: name.clone(),
            attnum: i16::try_from(offset + 1).unwrap_or(i16::MAX),
            type_oid: *type_oid,
            not_null: false,
            hidden_from_star: false,
        })
        .collect();
    let mut rte = RangeTblEntry {
        rte_index: index,
        alias: default_alias.clone(),
        relation_name: default_alias,
        namespace_name: String::new(),
        relation_oid: rusty_catalog::Oid::INVALID,
        relkind: RelKind::Table,
        columns: resolved_columns,
        subquery: Some(Box::new(subquery)),
        cte: None,
        function: None,
    };
    if let Some(alias) = alias {
        apply_alias(&mut rte, alias)?;
    }
    sync_subquery_column_names(&mut rte);
    push_rte(rtable, rte, position(span))?;
    Ok(JoinTree::RangeTblRef(index))
}

/// Analyzes a `FROM` item consisting of one or more set-returning function
/// calls.
///
/// Non-lateral constant calls are evaluated at planning time and expanded
/// into a `VALUES`-backed subquery. Lateral calls (including constant ones,
/// so their position relative to earlier `FROM` items is preserved) and calls
/// that reference earlier `FROM` items become a [`crate::query::FromFunction`]
/// entry resolved to a runtime function scan that is re-executed for every
/// outer row.
///
/// # Errors
///
/// Returns [`PlannerError::Unsupported`] for non-call expressions in `FROM`,
/// and any analysis or function error for the calls themselves.
#[allow(clippy::too_many_arguments)]
fn analyze_from_functions(
    catalog: &Catalog,
    functions: &[sql::Expr],
    with_ordinality: bool,
    lateral: bool,
    alias: &Option<Alias>,
    rtable: &mut Vec<RangeTblEntry>,
    outer: &[&[RangeTblEntry]],
    span: Span,
) -> Result<JoinTree, PlannerError> {
    if functions.is_empty() {
        return Err(PlannerError::Unsupported {
            feature: "set-returning functions in FROM".to_owned(),
            position: position(span),
        });
    }
    if functions.len() == 1
        && !lateral
        && let ExprKind::Function(call) = &functions[0].kind
        && function_basename(&call.name) == "unnest"
        && call.args.len() > 1
    {
        let mut levels: Vec<&[RangeTblEntry]> = Vec::with_capacity(outer.len() + 1);
        levels.push(rtable);
        levels.extend_from_slice(outer);
        let ctx = Ctx::new(catalog, &[], &levels);
        let mut evaluated = Vec::with_capacity(call.args.len());
        for arg in &call.args {
            let analyzed = analyze_expr(arg.expr(), &ctx, false)?;
            let Some(datum) = eval_constant_expression(&analyzed)? else {
                return Err(PlannerError::Unsupported {
                    feature: "multi-argument unnest with non-constant arguments".to_owned(),
                    position: position(call.span),
                });
            };
            let type_oid = infer_from_function_type(
                &datum,
                analyzed.expr_type(),
                std::slice::from_ref(&analyzed),
            );
            let values = match datum {
                Datum::Array(items) => items,
                Datum::Null => Vec::new(),
                other => vec![other],
            };
            evaluated.push(FromFunctionResult {
                name: "unnest".to_owned(),
                type_oid,
                values,
            });
        }
        return from_functions_constant_rte(
            evaluated,
            "unnest".to_owned(),
            with_ordinality,
            alias,
            rtable,
            span,
        );
    }
    if functions.len() == 1
        && let ExprKind::JsonTable(table) = &functions[0].kind
    {
        return analyze_json_table_from(
            catalog,
            table,
            with_ordinality,
            alias,
            rtable,
            outer,
            span,
        );
    }
    let mut analyzed_functions = Vec::with_capacity(functions.len());
    {
        let mut levels: Vec<&[RangeTblEntry]> = Vec::with_capacity(outer.len() + 1);
        levels.push(rtable);
        levels.extend_from_slice(outer);
        for expression in functions {
            let ExprKind::Function(call) = &expression.kind else {
                let feature = if matches!(expression.kind, ExprKind::JsonTable(_)) {
                    "JSON_TABLE in ROWS FROM"
                } else {
                    "set-returning functions in FROM"
                };
                return Err(PlannerError::Unsupported {
                    feature: feature.to_owned(),
                    position: position(expression.span),
                });
            };
            let expected_name = function_basename(&call.name);
            let ctx = Ctx::new(catalog, &[], &levels);
            let record_function = if functions.len() == 1 {
                JsonRecordKind::from_function_name(&expected_name)
            } else {
                None
            };
            let analyzed = if let Some((kind, is_jsonb)) = record_function {
                analyze_json_record_expr(
                    &ctx,
                    call,
                    kind,
                    is_jsonb,
                    alias.as_ref(),
                    false,
                )?
            } else {
                analyze_expr(expression, &ctx, false)?
            };
            let analyzed = match analyzed {
                Expr::JsonRecord { call: record, .. } => {
                    let name = record.kind.function_name(record.is_jsonb).to_owned();
                    analyzed_functions.push(AnalyzedFromFunction {
                        name,
                        args: Vec::new(),
                        result_type: OID_TEXT,
                        constant: None,
                        record: Some(record),
                    });
                    continue;
                }
                other => other,
            };
            let Expr::Func {
                name,
                args,
                result_type,
            } = &analyzed
            else {
                return Err(PlannerError::Unsupported {
                    feature: "set-returning functions in FROM".to_owned(),
                    position: position(expression.span),
                });
            };
            analyzed_functions.push(AnalyzedFromFunction {
                name: if name.is_empty() {
                    expected_name
                } else {
                    name.clone()
                },
                args: args.clone(),
                result_type: *result_type,
                constant: eval_constant_expression(&analyzed)?,
                record: None,
            });
        }
    }
    if !lateral && analyzed_functions.iter().all(|function| function.constant.is_some()) {
        let evaluated: Vec<FromFunctionResult> = analyzed_functions
            .iter()
            .map(|function| {
                let datum = function.constant.clone().unwrap_or(Datum::Null);
                let type_oid =
                    infer_from_function_type(&datum, function.result_type, &function.args);
                let values = match datum {
                    Datum::Array(items) => items,
                    Datum::Null => Vec::new(),
                    other => vec![other],
                };
                FromFunctionResult {
                    name: function.name.clone(),
                    type_oid,
                    values,
                }
            })
            .collect();
        let default_alias = if analyzed_functions.len() == 1 {
            analyzed_functions[0].name.clone()
        } else {
            "rows".to_owned()
        };
        return from_functions_constant_rte(
            evaluated,
            default_alias,
            with_ordinality,
            alias,
            rtable,
            span,
        );
    }

    let mut columns: Vec<(String, u32)> = Vec::new();
    for function in &analyzed_functions {
        if let Some(record) = &function.record {
            if record.kind == JsonRecordKind::PopulateRecordValid {
                columns.push((function.name.clone(), OID_BOOL));
            } else {
                for field in &record.fields {
                    columns.push((field.name.clone(), field.field_type.output_oid()));
                }
            }
        } else {
            columns.push((
                function.name.clone(),
                infer_from_function_type(&Datum::Null, function.result_type, &function.args),
            ));
        }
    }
    if with_ordinality {
        columns.push(("ordinality".to_owned(), OID_INT8));
    }
    let default_alias = if analyzed_functions.len() == 1 {
        analyzed_functions[0].name.clone()
    } else {
        "rows".to_owned()
    };
    let index = rtable.len() + 1;
    let resolved_columns: Vec<ResolvedColumn> = columns
        .iter()
        .enumerate()
        .map(|(offset, (name, type_oid))| ResolvedColumn {
            name: name.clone(),
            attnum: i16::try_from(offset + 1).unwrap_or(i16::MAX),
            type_oid: *type_oid,
            not_null: false,
            hidden_from_star: false,
        })
        .collect();
    let mut rte = RangeTblEntry {
        rte_index: index,
        alias: default_alias.clone(),
        relation_name: default_alias,
        namespace_name: String::new(),
        relation_oid: rusty_catalog::Oid::INVALID,
        relkind: RelKind::Table,
        columns: resolved_columns,
        subquery: None,
        cte: None,
        function: Some(crate::query::FromFunction {
            functions: analyzed_functions
                .iter()
                .map(|function| crate::query::FromFunctionCall {
                    name: function.name.clone(),
                    args: function.args.clone(),
                    record: function.record.clone(),
                })
                .collect(),
            with_ordinality,
        }),
    };
    if let Some(alias) = alias {
        apply_alias(&mut rte, alias)?;
    }
    push_rte(rtable, rte, position(span))?;
    Ok(JoinTree::RangeTblRef(index))
}

/// Adds a `VALUES`-backed subquery range-table entry with the given output
/// columns and rows.
fn add_values_subquery_rte(
    rtable: &mut Vec<RangeTblEntry>,
    default_alias: String,
    columns: &[(String, u32)],
    rows: &[Vec<Datum>],
    alias: &Option<Alias>,
    span: Span,
) -> Result<JoinTree, PlannerError> {
    let target_list: Vec<TargetEntry> = columns
        .iter()
        .enumerate()
        .map(|(offset, (name, type_oid))| TargetEntry {
            resno: offset + 1,
            name: name.clone(),
            expr: Expr::Var(Var {
                varno: 1,
                varattno: i16::try_from(offset + 1).unwrap_or(i16::MAX),
                relation: String::new(),
                name: name.clone(),
                var_type: *type_oid,
                varlevelsup: 0,
            }),
        })
        .collect();
    let mut value_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let mut constants = Vec::with_capacity(row.len());
        for (value, (_, type_oid)) in row.iter().zip(columns) {
            constants.push(datum_to_const_expr(value, *type_oid)?);
        }
        value_rows.push(constants);
    }
    let subquery = SelectQuery {
        rtable: Vec::new(),
        jointree: JoinTree::Empty,
        target_list,
        where_clause: None,
        group_by: Vec::new(),
        grouping_sets: Vec::new(),
        having: None,
        sort_clause: Vec::new(),
        limit: None,
        offset: None,
        distinct: false,
        distinct_on: Vec::new(),
        set_op: None,
        values: Some(value_rows),
        ctes: Vec::new(),
    };
    let index = rtable.len() + 1;
    let resolved_columns: Vec<ResolvedColumn> = columns
        .iter()
        .enumerate()
        .map(|(offset, (name, type_oid))| ResolvedColumn {
            name: name.clone(),
            attnum: i16::try_from(offset + 1).unwrap_or(i16::MAX),
            type_oid: *type_oid,
            not_null: false,
            hidden_from_star: false,
        })
        .collect();
    let mut rte = RangeTblEntry {
        rte_index: index,
        alias: default_alias.clone(),
        relation_name: default_alias,
        namespace_name: String::new(),
        relation_oid: rusty_catalog::Oid::INVALID,
        relkind: RelKind::Table,
        columns: resolved_columns,
        subquery: Some(Box::new(subquery)),
        cte: None,
        function: None,
    };
    if let Some(alias) = alias {
        apply_alias(&mut rte, alias)?;
    }
    sync_subquery_column_names(&mut rte);
    push_rte(rtable, rte, position(span))?;
    Ok(JoinTree::RangeTblRef(index))
}

/// One resolved column of a `JSON_TABLE` `COLUMNS` clause.
struct JsonTableColumnPlan {
    /// Column name.
    name: String,
    /// Output type OID.
    type_oid: u32,
    /// Whether this is a `FOR ORDINALITY` column.
    ordinality: bool,
    /// The column path, absent for `FOR ORDINALITY` columns.
    path: Option<JsonPath>,
    /// The `ON EMPTY` behavior.
    on_empty: Option<JsonBehaviorKind>,
    /// The `ON ERROR` behavior.
    on_error: Option<JsonBehaviorKind>,
    /// The evaluated `DEFAULT` expression for `ON EMPTY`.
    default_empty: Option<Datum>,
    /// The evaluated `DEFAULT` expression for `ON ERROR`.
    default_error: Option<Datum>,
}

/// The outcome of evaluating one `JSON_TABLE` column path.
enum JsonTableColumnOutcome {
    /// A concrete SQL value.
    Value(Datum),
    /// The path matched no item.
    Empty,
    /// Path evaluation or value conversion failed.
    Error {
        /// User-facing error message.
        message: String,
        /// SQLSTATE to report for `ERROR ON ERROR`.
        sqlstate: SqlState,
    },
}

/// Maps a raw SQL/JSON behavior kind to the function-layer behavior kind.
const fn json_behavior_kind(kind: sql::JsonBehaviorKind) -> JsonBehaviorKind {
    match kind {
        sql::JsonBehaviorKind::Error => JsonBehaviorKind::Error,
        sql::JsonBehaviorKind::Null => JsonBehaviorKind::Null,
        sql::JsonBehaviorKind::Default => JsonBehaviorKind::Default,
        sql::JsonBehaviorKind::Empty => JsonBehaviorKind::Empty,
        sql::JsonBehaviorKind::EmptyArray => JsonBehaviorKind::EmptyArray,
        sql::JsonBehaviorKind::EmptyObject => JsonBehaviorKind::EmptyObject,
        sql::JsonBehaviorKind::True => JsonBehaviorKind::True,
        sql::JsonBehaviorKind::False => JsonBehaviorKind::False,
        sql::JsonBehaviorKind::Unknown => JsonBehaviorKind::Unknown,
    }
}

/// Evaluates the `DEFAULT` expression of a column-level JSON behavior.
fn eval_json_table_default(
    behavior: &Option<sql::JsonBehavior>,
    ctx: &Ctx<'_>,
    type_oid: u32,
    column_name: &str,
) -> Result<Option<Datum>, PlannerError> {
    let Some(behavior) = behavior else {
        return Ok(None);
    };
    let Some(expr) = &behavior.expr else {
        return Ok(None);
    };
    let analyzed = analyze_expr(expr, ctx, false)?;
    let Some(value) = eval_constant_expression(&analyzed)? else {
        return Err(PlannerError::Unsupported {
            feature: format!("non-constant DEFAULT for JSON_TABLE column \"{column_name}\""),
            position: position(expr.span),
        });
    };
    if value.is_null() || value.type_oid() == type_oid {
        Ok(Some(value))
    } else {
        rusty_funcs::cast(&value, type_oid)
            .map(Some)
            .map_err(|error| json_table_function_error(error, position(expr.span)))
    }
}

/// Maps a function-layer error to a planner error with its SQLSTATE.
fn json_table_function_error(
    error: rusty_funcs::FuncError,
    position: Option<usize>,
) -> PlannerError {
    let sqlstate = match &error {
        rusty_funcs::FuncError::InvalidArgument(_) => SqlState::InvalidParameterValue,
        rusty_funcs::FuncError::InvalidTextRepresentation(_) => {
            SqlState::InvalidTextRepresentation
        }
        rusty_funcs::FuncError::UndefinedCast { .. } => SqlState::DatatypeMismatch,
        rusty_funcs::FuncError::UndefinedFunction { .. } => SqlState::UndefinedFunction,
        rusty_funcs::FuncError::Runtime { sqlstate, .. } if *sqlstate == "22P02" => {
            SqlState::InvalidTextRepresentation
        }
        rusty_funcs::FuncError::Runtime { sqlstate, .. } if *sqlstate == "22023" => {
            SqlState::InvalidParameterValue
        }
        rusty_funcs::FuncError::Runtime { sqlstate, .. } if *sqlstate == "42804" => {
            SqlState::DatatypeMismatch
        }
        _ => SqlState::FeatureNotSupported,
    };
    PlannerError::Message {
        sqlstate,
        message: error.to_string(),
        position,
    }
}

/// Parses the `JSON_TABLE` context value.
///
/// Returns `Ok(None)` for SQL `NULL`.
fn json_table_context(
    value: &Datum,
    position: Option<usize>,
) -> Result<Option<Jsonb>, PlannerError> {
    if value.is_null() {
        return Ok(None);
    }
    let text = match value {
        Datum::Json(text) | Datum::Jsonb(text) | Datum::Text(text) => text,
        other => {
            return Err(PlannerError::Message {
                sqlstate: SqlState::InvalidParameterValue,
                message: format!("expected json or jsonb, got {}", other.type_name()),
                position,
            });
        }
    };
    Jsonb::parse(text).map(Some).map_err(|_| PlannerError::Message {
        sqlstate: SqlState::InvalidParameterValue,
        message: format!("invalid input syntax for type json: \"{text}\""),
        position,
    })
}

/// Parses a `JSON_TABLE` path expression.
fn json_table_path(value: &Datum, position: Option<usize>) -> Result<JsonPath, PlannerError> {
    match value {
        Datum::JsonPath(path) => Ok(path.clone()),
        Datum::Text(text) => JsonPath::parse(text).map_err(|error| PlannerError::Message {
            sqlstate: SqlState::InvalidParameterValue,
            message: error.to_string(),
            position,
        }),
        other => Err(PlannerError::Message {
            sqlstate: SqlState::InvalidParameterValue,
            message: format!("expected jsonpath, got {}", other.type_name()),
            position,
        }),
    }
}

/// Renders a JSON value as the text passed to a column's type cast.
fn json_value_text(value: &JsonValue) -> String {
    match value {
        JsonValue::String(text) => text.clone(),
        JsonValue::Number(text) => text.clone(),
        JsonValue::Bool(flag) => (if *flag { "true" } else { "false" }).to_owned(),
        JsonValue::Null => "null".to_owned(),
        JsonValue::Array(_) | JsonValue::Object(_) => value.to_string(),
    }
}

/// Evaluates one non-ordinality column of a `JSON_TABLE` row.
fn evaluate_json_table_column(
    item: &JsonValue,
    column: &JsonTableColumnPlan,
) -> JsonTableColumnOutcome {
    let Some(path) = &column.path else {
        return JsonTableColumnOutcome::Empty;
    };
    let jsonb = match Jsonb::from_value(item.clone()) {
        Ok(value) => value,
        Err(error) => {
            return JsonTableColumnOutcome::Error {
                message: error.to_string(),
                sqlstate: SqlState::InvalidParameterValue,
            };
        }
    };
    let results = match path.evaluate(&jsonb) {
        Ok(results) => results,
        Err(error) => {
            return JsonTableColumnOutcome::Error {
                message: error.to_string(),
                sqlstate: SqlState::InvalidParameterValue,
            };
        }
    };
    if results.is_empty() {
        return JsonTableColumnOutcome::Empty;
    }
    if results.len() != 1 {
        return JsonTableColumnOutcome::Error {
            message: "JSON path expression in JSON_TABLE column should return singleton item."
                .to_owned(),
            sqlstate: SqlState::InvalidParameterValue,
        };
    }
    let value = &results[0];
    if matches!(value, JsonValue::Null) {
        return JsonTableColumnOutcome::Value(Datum::Null);
    }
    let text = if column.type_oid == OID_JSON || column.type_oid == OID_JSONB {
        value.to_string()
    } else {
        json_value_text(value)
    };
    if column.type_oid == OID_TEXT {
        return JsonTableColumnOutcome::Value(Datum::Text(text));
    }
    match rusty_funcs::cast(&Datum::Text(text), column.type_oid) {
        Ok(value) => JsonTableColumnOutcome::Value(value),
        Err(error) => JsonTableColumnOutcome::Error {
            message: error.to_string(),
            sqlstate: json_table_function_error(error, None).sqlstate(),
        },
    }
}

/// Applies a resolved `ON EMPTY`/`ON ERROR` behavior to a column value.
fn apply_json_table_behavior(
    behavior: JsonBehaviorKind,
    message: &str,
    default: Option<&Datum>,
    type_oid: u32,
    position: Option<usize>,
) -> Result<Datum, PlannerError> {
    match behavior {
        JsonBehaviorKind::Error => Err(PlannerError::Message {
            sqlstate: SqlState::InvalidParameterValue,
            message: message.to_owned(),
            position,
        }),
        JsonBehaviorKind::Null | JsonBehaviorKind::Unknown | JsonBehaviorKind::Empty => {
            Ok(Datum::Null)
        }
        JsonBehaviorKind::Default => Ok(default.cloned().unwrap_or(Datum::Null)),
        JsonBehaviorKind::EmptyArray => json_table_cast(Datum::Text("[]".to_owned()), type_oid),
        JsonBehaviorKind::EmptyObject => json_table_cast(Datum::Text("{}".to_owned()), type_oid),
        JsonBehaviorKind::True => json_table_cast(Datum::Bool(true), type_oid),
        JsonBehaviorKind::False => json_table_cast(Datum::Bool(false), type_oid),
    }
}

/// Casts a fixed behavior result to the column type.
fn json_table_cast(value: Datum, type_oid: u32) -> Result<Datum, PlannerError> {
    if value.type_oid() == type_oid {
        Ok(value)
    } else {
        rusty_funcs::cast(&value, type_oid).map_err(|error| json_table_function_error(error, None))
    }
}

/// Resolves a column outcome using the column's `ON EMPTY`/`ON ERROR`
/// behaviors.
fn resolve_json_table_column(
    outcome: JsonTableColumnOutcome,
    column: &JsonTableColumnPlan,
    position: Option<usize>,
) -> Result<Datum, PlannerError> {
    match outcome {
        JsonTableColumnOutcome::Value(value) => Ok(value),
        JsonTableColumnOutcome::Empty => {
            let behavior = column.on_empty.unwrap_or(JsonBehaviorKind::Null);
            apply_json_table_behavior(
                behavior,
                "JSON path expression returned no items",
                column.default_empty.as_ref(),
                column.type_oid,
                position,
            )
        }
        JsonTableColumnOutcome::Error { message, sqlstate } => {
            let behavior = column.on_error.unwrap_or(JsonBehaviorKind::Null);
            if behavior == JsonBehaviorKind::Error {
                Err(PlannerError::Message {
                    sqlstate,
                    message,
                    position,
                })
            } else {
                apply_json_table_behavior(
                    behavior,
                    &message,
                    column.default_error.as_ref(),
                    column.type_oid,
                    position,
                )
            }
        }
    }
}

/// Analyzes a `JSON_TABLE(...)` item in `FROM`.
///
/// The context, row path and column paths must be constant expressions; they
/// are evaluated at planning time and expanded into a `VALUES`-backed
/// subquery.
fn analyze_json_table_from(
    catalog: &Catalog,
    table: &sql::JsonTableExpr,
    with_ordinality: bool,
    alias: &Option<Alias>,
    rtable: &mut Vec<RangeTblEntry>,
    outer: &[&[RangeTblEntry]],
    span: Span,
) -> Result<JoinTree, PlannerError> {
    let mut levels: Vec<&[RangeTblEntry]> = Vec::with_capacity(outer.len() + 1);
    levels.push(rtable);
    levels.extend_from_slice(outer);
    let ctx = Ctx::new(catalog, &[], &levels);

    let context_expr = analyze_expr(&table.context, &ctx, false)?;
    let context_position = position(table.context.span);
    let Some(context_value) = eval_constant_expression(&context_expr)? else {
        return Err(PlannerError::Unsupported {
            feature: "JSON_TABLE with a non-constant context".to_owned(),
            position: context_position,
        });
    };
    let context = json_table_context(&context_value, context_position)?;

    let path_expr = analyze_expr(&table.path, &ctx, false)?;
    let path_position = position(table.path.span);
    let Some(path_value) = eval_constant_expression(&path_expr)? else {
        return Err(PlannerError::Unsupported {
            feature: "JSON_TABLE with a non-constant row path".to_owned(),
            position: path_position,
        });
    };
    let row_path = json_table_path(&path_value, path_position)?;
    let table_on_error = table
        .on_error
        .as_ref()
        .map(|behavior| json_behavior_kind(behavior.kind));

    if table.columns.is_empty() {
        return Err(PlannerError::Syntax {
            message: "JSON_TABLE requires a COLUMNS clause".to_owned(),
            position: position(table.span),
        });
    }

    let default_path = JsonPath::parse("$").map_err(|error| PlannerError::Syntax {
        message: error.to_string(),
        position: position(table.span),
    })?;
    let mut seen = HashSet::new();
    let mut columns = Vec::with_capacity(table.columns.len());
    for column in &table.columns {
        let name = column.name.value.clone();
        if !seen.insert(name.clone()) {
            return Err(PlannerError::DuplicateColumn {
                name,
                position: position(column.name.span),
            });
        }
        if column.ordinality {
            columns.push(JsonTableColumnPlan {
                name,
                type_oid: OID_INT4,
                ordinality: true,
                path: None,
                on_empty: None,
                on_error: None,
                default_empty: None,
                default_error: None,
            });
            continue;
        }
        let type_oid = match &column.type_name {
            Some(type_name) => resolve_type_name(catalog, type_name)?,
            None => OID_TEXT,
        };
        let column_path = match &column.path {
            Some(path) => {
                let analyzed = analyze_expr(path, &ctx, false)?;
                let path_position = position(path.span);
                let Some(path_value) = eval_constant_expression(&analyzed)? else {
                    return Err(PlannerError::Unsupported {
                        feature: format!(
                            "JSON_TABLE with a non-constant path for column \"{name}\""
                        ),
                        position: path_position,
                    });
                };
                json_table_path(&path_value, path_position)?
            }
            None => default_path.clone(),
        };
        let on_empty = column
            .on_empty
            .as_ref()
            .map(|behavior| json_behavior_kind(behavior.kind));
        let on_error = column
            .on_error
            .as_ref()
            .map(|behavior| json_behavior_kind(behavior.kind));
        let default_empty = eval_json_table_default(&column.on_empty, &ctx, type_oid, &name)?;
        let default_error = eval_json_table_default(&column.on_error, &ctx, type_oid, &name)?;
        columns.push(JsonTableColumnPlan {
            name,
            type_oid,
            ordinality: false,
            path: Some(column_path),
            on_empty,
            on_error,
            default_empty,
            default_error,
        });
    }

    let mut rows: Vec<Vec<Datum>> = Vec::new();
    if let Some(context) = &context {
        match row_path.evaluate(context) {
            Ok(items) => {
                for (row_index, item) in items.iter().enumerate() {
                    let mut row =
                        Vec::with_capacity(columns.len() + usize::from(with_ordinality));
                    for column in &columns {
                        if column.ordinality {
                            row.push(Datum::Int4(
                                i32::try_from(row_index + 1).unwrap_or(i32::MAX),
                            ));
                            continue;
                        }
                        let outcome = evaluate_json_table_column(item, column);
                        let value = resolve_json_table_column(
                            outcome,
                            column,
                            position(table.columns[0].span),
                        )?;
                        row.push(value);
                    }
                    if with_ordinality {
                        row.push(Datum::Int8(
                            i64::try_from(row_index + 1).unwrap_or(i64::MAX),
                        ));
                    }
                    rows.push(row);
                }
            }
            Err(error) => {
                if table_on_error.unwrap_or(JsonBehaviorKind::Null) == JsonBehaviorKind::Error {
                    return Err(PlannerError::Message {
                        sqlstate: SqlState::InvalidParameterValue,
                        message: error.to_string(),
                        position: path_position,
                    });
                }
            }
        }
    }

    let mut output_columns: Vec<(String, u32)> = columns
        .iter()
        .map(|column| (column.name.clone(), column.type_oid))
        .collect();
    if with_ordinality {
        output_columns.push(("ordinality".to_owned(), OID_INT8));
    }
    add_values_subquery_rte(
        rtable,
        "json_table".to_owned(),
        &output_columns,
        &rows,
        alias,
        span,
    )
}

/// Infers the element/output type of a set-returning function from its
/// result, declared return type or argument type.
fn infer_from_function_type(datum: &Datum, result_type: u32, args: &[Expr]) -> u32 {
    if let Datum::Array(items) = datum
        && let Some(element) = items.iter().find(|item| !item.is_null())
    {
        return element.type_oid();
    }
    if !datum.is_null() && !matches!(datum, Datum::Array(_)) {
        return datum.type_oid();
    }
    if let Some(element) = rusty_types::typeio::array_element_oid(result_type) {
        return element;
    }
    if let Some(arg) = args.first() {
        if let Some(element) = rusty_types::typeio::array_element_oid(arg.expr_type()) {
            return element;
        }
        if let Expr::Array { element_type, .. } = arg
            && *element_type != OID_UNKNOWN
            && *element_type != OID_INVALID
        {
            return *element_type;
        }
        let arg_type = arg.expr_type();
        if arg_type != OID_UNKNOWN && arg_type != OID_INVALID && arg_type != rusty_funcs::OID_ANY
        {
            return arg_type;
        }
    }
    if result_type != OID_UNKNOWN && result_type != OID_INVALID && result_type != rusty_funcs::OID_ANY
    {
        return result_type;
    }
    OID_TEXT
}

/// Evaluates a planner expression that only depends on constants.
///
/// Returns `Ok(None)` when the expression contains a column reference,
/// parameter or other non-constant construct.
fn eval_constant_expression(expr: &Expr) -> Result<Option<Datum>, PlannerError> {
    match expr {
        Expr::Const(constant) => Ok(Some(constant_to_datum(constant)?)),
        Expr::Cast {
            expr,
            target_type,
            typmod,
        } => {
            let Some(value) = eval_constant_expression(expr)? else {
                return Ok(None);
            };
            if *target_type == OID_UNKNOWN
                || *target_type == OID_INVALID
                || *target_type == rusty_funcs::OID_ANY
                || (value.type_oid() == *target_type && *typmod < 0)
            {
                return Ok(Some(value));
            }
            rusty_funcs::cast_with_typmod(&value, *target_type, *typmod)
                .map(Some)
                .map_err(|error| from_function_error(error, None))
        }
        Expr::Array {
            elements,
            element_type,
        } => {
            let mut items = Vec::with_capacity(elements.len());
            for element in elements {
                let Some(value) = eval_constant_expression(element)? else {
                    return Ok(None);
                };
                let value = if value.is_null()
                    || *element_type == OID_UNKNOWN
                    || *element_type == OID_INVALID
                    || value.type_oid() == *element_type
                {
                    value
                } else {
                    rusty_funcs::cast(&value, *element_type)
                        .map_err(|error| from_function_error(error, None))?
                };
                items.push(value);
            }
            Ok(Some(Datum::Array(items)))
        }
        Expr::Unary { op, expr, .. } => {
            let Some(value) = eval_constant_expression(expr)? else {
                return Ok(None);
            };
            match op {
                UnaryKind::Plus => Ok(Some(value)),
                UnaryKind::Minus => {
                    if value.is_null() {
                        return Ok(Some(Datum::Null));
                    }
                    let name = match value.type_oid() {
                        OID_INT2 => "int2um",
                        OID_INT4 => "int4um",
                        OID_INT8 => "int8um",
                        OID_FLOAT4 => "float4um",
                        OID_FLOAT8 => "float8um",
                        OID_NUMERIC => "numeric_uminus",
                        OID_INTERVAL => "interval_um",
                        _ => "int4um",
                    };
                    registry()
                        .call(name, &[value])
                        .map(Some)
                        .map_err(|error| from_function_error(error, None))
                }
                UnaryKind::Not => match value {
                    Datum::Null => Ok(Some(Datum::Null)),
                    Datum::Bool(flag) => Ok(Some(Datum::Bool(!flag))),
                    _ => Err(PlannerError::TypeMismatch {
                        message: "argument of NOT must be type boolean".to_owned(),
                        position: None,
                    }),
                },
            }
        }
        Expr::Func { name, args, .. } => {
            let mut values = Vec::with_capacity(args.len());
            for arg in args {
                let Some(value) = eval_constant_expression(arg)? else {
                    return Ok(None);
                };
                values.push(value);
            }
            registry()
                .call(name, &values)
                .map(Some)
                .map_err(|error| from_function_error(error, None))
        }
        Expr::JsonRecord { call, .. } => {
            let base = match &call.base {
                Some(base) => match eval_constant_expression(base)? {
                    Some(value) => Some(value),
                    None => return Ok(None),
                },
                None => None,
            };
            let Some(json) = eval_constant_expression(&call.json)? else {
                return Ok(None);
            };
            rusty_funcs::eval_json_record(
                call.kind,
                call.is_jsonb,
                &call.fields,
                base.as_ref(),
                &json,
            )
            .map(Some)
            .map_err(|error| from_function_error(error, None))
        }
        Expr::JsonFunction {
            kind,
            context,
            path,
            on_empty,
            on_error,
            result_type,
        } => {
            let Some(context_value) = eval_constant_expression(context)? else {
                return Ok(None);
            };
            let Some(path_value) = eval_constant_expression(path)? else {
                return Ok(None);
            };
            let outcome = eval_json_function(*kind, &context_value, &path_value, *result_type)
                .map_err(|error| from_function_error(error, None))?;
            let empty_behavior = on_empty
                .as_ref()
                .map_or(JsonBehaviorKind::Null, |behavior| behavior.kind);
            let default_error = match kind {
                JsonFuncKind::Exists => JsonBehaviorKind::False,
                JsonFuncKind::Value | JsonFuncKind::Query => JsonBehaviorKind::Null,
            };
            let error_behavior = on_error
                .as_ref()
                .map_or(default_error, |behavior| behavior.kind);
            match resolve_json_outcome(outcome, empty_behavior, error_behavior, *result_type)
                .map_err(|error| from_function_error(error, None))?
            {
                ResolvedJsonOutcome::Value(value) => Ok(Some(value)),
                ResolvedJsonOutcome::DefaultEmpty => {
                    eval_json_default(on_empty.as_ref(), *result_type)
                }
                ResolvedJsonOutcome::DefaultError => {
                    eval_json_default(on_error.as_ref(), *result_type)
                }
            }
        }
        _ => Ok(None),
    }
}

/// Evaluates the `DEFAULT` expression of a JSON behavior at plan time.
fn eval_json_default(
    behavior: Option<&JsonBehaviorExpr>,
    result_type: u32,
) -> Result<Option<Datum>, PlannerError> {
    let Some(default) = behavior.and_then(|behavior| behavior.expr.as_deref()) else {
        return Ok(Some(Datum::Null));
    };
    let Some(value) = eval_constant_expression(default)? else {
        return Ok(None);
    };
    if value.is_null()
        || value.type_oid() == result_type
        || result_type == OID_UNKNOWN
        || result_type == OID_INVALID
        || result_type == rusty_funcs::OID_ANY
    {
        Ok(Some(value))
    } else {
        rusty_funcs::cast(&value, result_type)
            .map(Some)
            .map_err(|error| from_function_error(error, None))
    }
}

/// Converts an analyzed literal constant to a runtime datum.
fn constant_to_datum(constant: &Const) -> Result<Datum, PlannerError> {
    let base = match &constant.value {
        ConstValue::Null => Datum::Null,
        ConstValue::Boolean(value) => Datum::Bool(*value),
        ConstValue::String(value) => Datum::Text(value.clone()),
        ConstValue::Number(value) => match constant.const_type {
            OID_INVALID | OID_UNKNOWN => match value.parse::<i64>() {
                Ok(integer) => Datum::Int8(integer),
                Err(_) => Datum::Text(value.clone()),
            },
            _ => Datum::Text(value.clone()),
        },
    };
    if base.is_null() || constant.const_type == OID_INVALID || constant.const_type == OID_UNKNOWN {
        return Ok(base);
    }
    if base.type_oid() == constant.const_type {
        return Ok(base);
    }
    rusty_funcs::cast(&base, constant.const_type)
        .map_err(|error| from_function_error(error, None))
}

/// Converts an evaluated datum into a `Const` expression of `column_type`.
fn datum_to_const_expr(value: &Datum, column_type: u32) -> Result<Expr, PlannerError> {
    if value.is_null() {
        return Ok(Expr::Const(Const {
            value: ConstValue::Null,
            const_type: column_type,
        }));
    }
    let value = if column_type != OID_UNKNOWN
        && column_type != OID_INVALID
        && column_type != rusty_funcs::OID_ANY
        && value.type_oid() != column_type
        && !matches!(value, Datum::Array(_))
    {
        rusty_funcs::cast(value, column_type)
            .map_err(|error| from_function_error(error, None))?
    } else {
        value.clone()
    };
    let const_value = match &value {
        Datum::Null => ConstValue::Null,
        Datum::Bool(flag) => ConstValue::Boolean(*flag),
        Datum::Int2(number) => ConstValue::Number(number.to_string()),
        Datum::Int4(number) => ConstValue::Number(number.to_string()),
        Datum::Int8(number) => ConstValue::Number(number.to_string()),
        Datum::Oid(number) => ConstValue::Number(number.to_string()),
        Datum::Float4(number) => ConstValue::Number(number.to_string()),
        Datum::Float8(number) => ConstValue::Number(number.to_string()),
        Datum::Numeric(number) => ConstValue::Number(number.to_string()),
        Datum::Text(text) => ConstValue::String(text.clone()),
        other => ConstValue::String(other.to_string()),
    };
    Ok(Expr::Const(Const {
        value: const_value,
        const_type: column_type,
    }))
}

/// Converts a function error into a planner error.
fn from_function_error(error: rusty_funcs::FuncError, position: Option<usize>) -> PlannerError {
    let sqlstate = match error.sqlstate() {
        "22P02" => SqlState::InvalidTextRepresentation,
        "22023" => SqlState::InvalidParameterValue,
        "22004" => SqlState::NullValueNotAllowed,
        "42704" => SqlState::UndefinedObject,
        "42804" => SqlState::DatatypeMismatch,
        "42846" => SqlState::DatatypeMismatch,
        "42883" => SqlState::UndefinedFunction,
        "42601" => SqlState::SyntaxError,
        "42P01" => SqlState::UndefinedTable,
        "42703" => SqlState::UndefinedColumn,
        "58P01" => SqlState::UndefinedFile,
        "42710" => SqlState::DuplicateObject,
        "42602" => SqlState::InvalidName,
        "55006" => SqlState::ObjectInUse,
        "55000" => SqlState::ObjectNotInPrerequisiteState,
        "39P03" => SqlState::EventTriggerProtocolViolated,
        "0A000" => SqlState::FeatureNotSupported,
        _ => SqlState::FeatureNotSupported,
    };
    PlannerError::Message {
        sqlstate,
        message: error.to_string(),
        position,
    }
}

/// Keeps the output names of a subquery's plan in sync with the range-table
/// entry after a column alias list renamed its columns.
fn sync_subquery_column_names(rte: &mut RangeTblEntry) {
    let names: Vec<String> = rte
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    if let Some(subquery) = rte.subquery.as_mut() {
        for (entry, name) in subquery.target_list.iter_mut().zip(&names) {
            entry.name = name.clone();
        }
        if let Some(set_op) = subquery.set_op.as_mut() {
            for (entry, name) in set_op.target_list.iter_mut().zip(&names) {
                entry.name = name.clone();
            }
        }
    }
}

fn resolve_in_rtes(
    rtable: &[RangeTblEntry],
    indexes: &[usize],
    name: &str,
    position: Option<usize>,
) -> Result<Var, PlannerError> {
    let mut matches = Vec::new();
    for index in indexes {
        let Some(rte) = rtable.iter().find(|rte| rte.rte_index == *index) else {
            continue;
        };
        for column in &rte.columns {
            if !column.hidden_from_star && column.name == name {
                matches.push(Var {
                    varno: rte.rte_index,
                    relation: rte.alias.clone(),
                    varattno: column.attnum,
                    name: column.name.clone(),
                    var_type: column.type_oid,
                    varlevelsup: 0,
                });
            }
        }
    }
    match matches.len() {
        0 => Err(PlannerError::UndefinedColumn {
            name: name.to_owned(),
            position,
        }),
        1 => Ok(matches.remove(0)),
        _ => Err(PlannerError::AmbiguousColumn {
            name: name.to_owned(),
            position,
        }),
    }
}

fn hide_column(rtable: &mut [RangeTblEntry], indexes: &[usize], name: &str) {
    for entry in rtable {
        if indexes.contains(&entry.rte_index) {
            for column in &mut entry.columns {
                if column.name == name && !column.hidden_from_star {
                    column.hidden_from_star = true;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Column references
// ---------------------------------------------------------------------------

/// The syntactic clause an expression is analyzed in.
///
/// It controls whether aggregates and window functions are allowed and the
/// PostgreSQL wording of the error when one is placed in the wrong clause.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Clause {
    Target,
    Where,
    JoinOn,
    GroupBy,
    Having,
    OrderBy,
    DistinctOn,
    Values,
    Update,
    Returning,
    MergeWhen,
    AggregateArg,
    WindowArg,
    WindowDefinition,
    Filter,
    IndexExpression,
}

impl Clause {
    /// The clause name used by PostgreSQL's aggregate placement messages.
    const fn aggregate_location(self) -> &'static str {
        match self {
            Self::Where => "WHERE",
            Self::JoinOn => "JOIN conditions",
            Self::GroupBy => "GROUP BY",
            Self::Having => "HAVING",
            Self::OrderBy => "ORDER BY",
            Self::DistinctOn => "DISTINCT ON",
            Self::Values => "VALUES",
            Self::Update => "UPDATE",
            Self::Returning => "RETURNING",
            Self::MergeWhen => "MERGE WHEN conditions",
            Self::Filter => "FILTER",
            Self::IndexExpression => "index expression",
            Self::WindowArg | Self::WindowDefinition => "window definitions",
            Self::AggregateArg | Self::Target => "",
        }
    }

    /// The clause name used by PostgreSQL's window placement messages.
    const fn window_location(self) -> &'static str {
        match self {
            Self::Where => "WHERE",
            Self::JoinOn => "JOIN conditions",
            Self::GroupBy => "GROUP BY",
            Self::Having => "HAVING",
            Self::OrderBy => "ORDER BY",
            Self::DistinctOn => "DISTINCT ON",
            Self::Values => "VALUES",
            Self::Update => "UPDATE",
            Self::Returning => "RETURNING",
            Self::MergeWhen => "MERGE WHEN conditions",
            Self::Filter => "FILTER",
            Self::IndexExpression => "index expression",
            Self::WindowArg | Self::WindowDefinition | Self::AggregateArg | Self::Target => "",
        }
    }
}

/// Analysis context: the catalog plus the stack of range tables, innermost
/// first. The stack is what makes correlated subquery references
/// (`varlevelsup > 0`) resolvable.
struct Ctx<'a> {
    catalog: &'a Catalog,
    levels: Vec<&'a [RangeTblEntry]>,
    windows: Vec<sql::NamedWindow>,
    ctes: Vec<crate::query::CteQuery>,
    allow_windows: bool,
    clause: Clause,
    /// Set while analyzing a DML `RETURNING` list, where `OLD` and `NEW`
    /// pseudo-relations are available.
    returning: Option<ReturningContext>,
}

/// How unqualified column references resolve in a `RETURNING` list.
#[derive(Debug, Clone, Copy)]
struct ReturningContext {
    /// Whether an unqualified reference denotes the new row (`NEW`).
    default_new: bool,
}

impl<'a> Ctx<'a> {
    /// Context for one query with `outer` enclosing range tables.
    fn new(
        catalog: &'a Catalog,
        rtable: &'a [RangeTblEntry],
        outer: &[&'a [RangeTblEntry]],
    ) -> Self {
        let mut levels = Vec::with_capacity(outer.len() + 1);
        levels.push(rtable);
        levels.extend_from_slice(outer);
        Self {
            catalog,
            levels,
            windows: Vec::new(),
            ctes: Vec::new(),
            allow_windows: true,
            clause: Clause::Target,
            returning: None,
        }
    }

    /// Context with no range table (for example `INSERT ... VALUES`).
    fn empty(catalog: &'a Catalog) -> Self {
        Self {
            catalog,
            levels: Vec::new(),
            windows: Vec::new(),
            ctes: Vec::new(),
            allow_windows: true,
            clause: Clause::Target,
            returning: None,
        }
    }

    /// A copy of this context that rejects window functions.
    fn without_windows(&self) -> Ctx<'a> {
        Ctx {
            catalog: self.catalog,
            levels: self.levels.clone(),
            windows: self.windows.clone(),
            ctes: self.ctes.clone(),
            allow_windows: false,
            clause: self.clause,
            returning: self.returning,
        }
    }

    /// A copy of this context bound to another clause.
    fn in_clause(&self, clause: Clause) -> Ctx<'a> {
        Ctx {
            catalog: self.catalog,
            levels: self.levels.clone(),
            windows: self.windows.clone(),
            ctes: self.ctes.clone(),
            allow_windows: self.allow_windows,
            clause,
            returning: self.returning,
        }
    }

    /// A copy of this context bound to another clause with window functions
    /// disabled, producing the same context as
    /// `in_clause(clause).without_windows()` in a single clone.
    fn in_clause_no_windows(&self, clause: Clause) -> Ctx<'a> {
        Ctx {
            catalog: self.catalog,
            levels: self.levels.clone(),
            windows: self.windows.clone(),
            ctes: self.ctes.clone(),
            allow_windows: false,
            clause,
            returning: self.returning,
        }
    }

    /// The innermost range table.
    fn rtable(&self) -> &[RangeTblEntry] {
        self.levels.first().copied().unwrap_or(&[])
    }

    /// The error for an aggregate used where `allow_aggregates` is false.
    fn aggregate_not_allowed(&self, position: Option<usize>) -> PlannerError {
        let message = if self.clause == Clause::AggregateArg {
            "aggregate function calls cannot be nested".to_owned()
        } else {
            format!(
                "aggregate functions are not allowed in {}",
                self.clause.aggregate_location()
            )
        };
        PlannerError::Grouping { message, position }
    }

    /// The error for a window function used where windows are not allowed.
    fn window_not_allowed(&self, position: Option<usize>) -> PlannerError {
        match self.clause {
            Clause::AggregateArg => PlannerError::Grouping {
                message: "aggregate function calls cannot contain window function calls".to_owned(),
                position,
            },
            Clause::WindowArg => PlannerError::Window {
                message: "window function calls cannot be nested".to_owned(),
                position,
            },
            Clause::WindowDefinition => PlannerError::Window {
                message: "window functions are not allowed in window definitions".to_owned(),
                position,
            },
            other => PlannerError::Window {
                message: format!(
                    "window functions are not allowed in {}",
                    other.window_location()
                ),
                position,
            },
        }
    }
}

/// Resolves a column reference inside a DML `RETURNING` list.
///
/// `OLD.col` and `NEW.col` address the old and new table rows, which the
/// executor lays out as two consecutive copies of the target relation.
/// Unqualified references resolve to the same row as `NEW` for
/// `INSERT`/`UPDATE` and `OLD` for `DELETE` (range-table index 1); the other
/// row uses index 2. Returns `None` for ordinary references so normal
/// resolution applies.
fn resolve_returning_column(
    ctx: &Ctx<'_>,
    column_ref: &ColumnRef,
) -> Result<Option<Var>, PlannerError> {
    let Some(returning) = ctx.returning else {
        return Ok(None);
    };
    let parts = &column_ref.parts;
    if parts.len() == 2 && !parts[0].quoted {
        let qualifier = parts[0].value.as_str();
        let is_old = qualifier.eq_ignore_ascii_case("old");
        let is_new = qualifier.eq_ignore_ascii_case("new");
        if is_old || is_new {
            let rte = ctx
                .rtable()
                .iter()
                .find(|rte| rte.rte_index == 1)
                .or_else(|| ctx.rtable().first())
                .ok_or_else(|| PlannerError::UndefinedTable {
                    name: qualifier.to_owned(),
                    position: position(parts[0].span),
                })?;
            let name = &parts[1].value;
            let column = rte.column(name).ok_or_else(|| PlannerError::UndefinedColumn {
                name: name.clone(),
                position: position(parts[1].span),
            })?;
            let varno = if is_new == returning.default_new { 1 } else { 2 };
            return Ok(Some(Var {
                varno,
                relation: if is_new {
                    "new".to_owned()
                } else {
                    "old".to_owned()
                },
                varattno: column.attnum,
                name: column.name.clone(),
                var_type: column.type_oid,
                varlevelsup: 0,
            }));
        }
    }
    Ok(None)
}

fn resolve_column_ref(ctx: &Ctx<'_>, column_ref: &ColumnRef) -> Result<Var, PlannerError> {
    for (level, rtable) in ctx.levels.iter().enumerate() {
        if let Some(mut var) = resolve_at_level(rtable, column_ref)? {
            var.varlevelsup = level;
            return Ok(var);
        }
    }
    let parts = &column_ref.parts;
    let position = parts.first().and_then(|part| position(part.span));
    match parts.len() {
        1 => Err(PlannerError::UndefinedColumn {
            name: parts[0].value.clone(),
            position,
        }),
        2 => Err(PlannerError::UndefinedTable {
            name: parts[0].value.clone(),
            position,
        }),
        3 => Err(PlannerError::UndefinedTable {
            name: format!("{}.{}", parts[0].value, parts[1].value),
            position,
        }),
        _ => Err(PlannerError::Syntax {
            message: "improper qualified name (too many dotted names)".to_owned(),
            position,
        }),
    }
}

/// Resolves a single-part name as a whole-row reference to a range-table
/// entry whose alias or relation name matches it.
///
/// Only consulted after ordinary column resolution found no column, so a
/// column with the same name as a table always wins.
fn resolve_whole_row<'a>(
    ctx: &'a Ctx<'_>,
    column_ref: &ColumnRef,
) -> Option<(usize, &'a RangeTblEntry)> {
    let parts = &column_ref.parts;
    if parts.len() != 1 {
        return None;
    }
    let name = parts[0].value.as_str();
    for (level, rtable) in ctx.levels.iter().enumerate() {
        let mut matches = rtable
            .iter()
            .filter(|rte| rte.alias == name || rte.relation_name == name);
        if let Some(rte) = matches.next() {
            if matches.next().is_none() {
                return Some((level, rte));
            }
            return None;
        }
    }
    None
}

/// Builds the `Var` for one column of a range-table entry at a given
/// nesting level.
fn whole_row_var(rte: &RangeTblEntry, column: &ResolvedColumn, level: usize) -> Var {
    Var {
        varno: rte.rte_index,
        relation: rte.alias.clone(),
        varattno: column.attnum,
        name: column.name.clone(),
        var_type: column.type_oid,
        varlevelsup: level,
    }
}

/// Builds the whole-row expression of a range-table entry as a composite
/// text value, in attribute order.
fn whole_row_expr(rte: &RangeTblEntry, level: usize) -> Expr {
    let fields = rte
        .columns
        .iter()
        .map(|column| Expr::Var(whole_row_var(rte, column, level)))
        .collect();
    Expr::Composite {
        fields,
        result_type: OID_TEXT,
    }
}

/// Recognizes a SQL expression that refers to a whole row of a range-table
/// entry.
///
/// Returns `Ok(None)` when the expression is not a single-part column
/// reference, or when it resolves to an ordinary column (columns take
/// precedence over whole-row references).
fn whole_row_of_sql_expr(
    ctx: &Ctx<'_>,
    expr: &SqlExpr,
) -> Result<Option<(usize, RangeTblEntry)>, PlannerError> {
    let inner = match &expr.kind {
        ExprKind::Nested(inner) => inner.as_ref(),
        _ => expr,
    };
    let ExprKind::ColumnRef(column_ref) = &inner.kind else {
        return Ok(None);
    };
    if column_ref.parts.len() != 1 {
        return Ok(None);
    }
    match resolve_column_ref(ctx, column_ref) {
        Ok(_) => Ok(None),
        Err(PlannerError::UndefinedColumn { .. }) => Ok(resolve_whole_row(ctx, column_ref)
            .map(|(level, rte)| (level, rte.clone()))),
        Err(error) => Err(error),
    }
}

/// Attribute number PostgreSQL gives the `tableoid` system column.
const TABLEOID_ATTNUM: i16 = -7;

/// The `tableoid` reference of a relation that does not expose it as a real
/// column.
fn system_tableoid_var(rte: &RangeTblEntry) -> Var {
    Var {
        varno: rte.rte_index,
        varattno: TABLEOID_ATTNUM,
        relation: rte.alias.clone(),
        name: "tableoid".to_owned(),
        var_type: OID_OID,
        varlevelsup: 0,
    }
}

/// Resolves a column reference against one range table.
///
/// Returns `Ok(None)` when the name is not present at this level, so the
/// caller can look in an enclosing query. Ambiguity and a known qualifier with
/// an unknown column are errors at this level.
fn resolve_at_level(
    rtable: &[RangeTblEntry],
    column_ref: &ColumnRef,
) -> Result<Option<Var>, PlannerError> {
    let parts = &column_ref.parts;
    let position = parts.first().and_then(|part| position(part.span));
    match parts.len() {
        1 => {
            let name = &parts[0].value;
            let mut found: Option<Var> = None;
            let mut ambiguous = false;
            for rte in rtable {
                for column in &rte.columns {
                    if (!column.hidden_from_star || name == "tableoid") && column.name == *name {
                        if found.is_none() {
                            found = Some(Var {
                                varno: rte.rte_index,
                                relation: rte.alias.clone(),
                                varattno: column.attnum,
                                name: column.name.clone(),
                                var_type: column.type_oid,
                                varlevelsup: 0,
                            });
                        } else {
                            ambiguous = true;
                        }
                    }
                }
                if name == "tableoid" && rte.column("tableoid").is_none() {
                    if found.is_none() {
                        found = Some(system_tableoid_var(rte));
                    } else {
                        ambiguous = true;
                    }
                }
            }
            if ambiguous {
                Err(PlannerError::AmbiguousColumn {
                    name: name.clone(),
                    position,
                })
            } else {
                Ok(found)
            }
        }
        2 => {
            let qualifier = &parts[0].value;
            let name = &parts[1].value;
            let matching: Vec<&RangeTblEntry> = rtable
                .iter()
                .filter(|rte| rte.alias == *qualifier)
                .collect();
            match matching.len() {
                0 => Ok(None),
                1 => {
                    let rte = matching[0];
                    if let Some(column) = rte.column(name) {
                        Ok(Some(Var {
                            varno: rte.rte_index,
                            relation: rte.alias.clone(),
                            varattno: column.attnum,
                            name: column.name.clone(),
                            var_type: column.type_oid,
                            varlevelsup: 0,
                        }))
                    } else if name == "tableoid" {
                        Ok(Some(system_tableoid_var(rte)))
                    } else {
                        Err(PlannerError::UndefinedColumn {
                            name: name.clone(),
                            position,
                        })
                    }
                }
                _ => Err(PlannerError::AmbiguousAlias {
                    name: qualifier.clone(),
                    position,
                }),
            }
        }
        3 => {
            let schema = &parts[0].value;
            let qualifier = &parts[1].value;
            let name = &parts[2].value;
            let matching: Vec<&RangeTblEntry> = rtable
                .iter()
                .filter(|rte| rte.alias == *qualifier && rte.namespace_name == *schema)
                .collect();
            match matching.len() {
                0 => Ok(None),
                1 => {
                    let rte = matching[0];
                    if let Some(column) = rte.column(name) {
                        Ok(Some(Var {
                            varno: rte.rte_index,
                            relation: rte.alias.clone(),
                            varattno: column.attnum,
                            name: column.name.clone(),
                            var_type: column.type_oid,
                            varlevelsup: 0,
                        }))
                    } else if name == "tableoid" {
                        Ok(Some(system_tableoid_var(rte)))
                    } else {
                        Err(PlannerError::UndefinedColumn {
                            name: name.clone(),
                            position,
                        })
                    }
                }
                _ => Err(PlannerError::AmbiguousAlias {
                    name: qualifier.clone(),
                    position,
                }),
            }
        }
        _ => Err(PlannerError::Syntax {
            message: "improper qualified name (too many dotted names)".to_owned(),
            position,
        }),
    }
}

// ---------------------------------------------------------------------------
// Expressions
// ---------------------------------------------------------------------------

fn analyze_expr(
    expr: &SqlExpr,
    ctx: &Ctx<'_>,
    allow_aggregates: bool,
) -> Result<Expr, PlannerError> {
    match &expr.kind {
        ExprKind::ColumnRef(column_ref) => {
            if column_ref.parts.len() == 1 && !column_ref.parts[0].quoted {
                let raw_name = column_ref.parts[0].value.as_str();
                let function = if raw_name.eq_ignore_ascii_case("current_user")
                    || raw_name.eq_ignore_ascii_case("user")
                    || raw_name.eq_ignore_ascii_case("current_role")
                {
                    Some("current_user")
                } else if raw_name.eq_ignore_ascii_case("session_user") {
                    Some("session_user")
                } else if raw_name.eq_ignore_ascii_case("system_user") {
                    Some("system_user")
                } else if raw_name.eq_ignore_ascii_case("current_schema") {
                    Some("current_schema")
                } else if raw_name.eq_ignore_ascii_case("current_catalog")
                    || raw_name.eq_ignore_ascii_case("current_database")
                {
                    Some("current_database")
                } else {
                    None
                };
                if let Some(name) = function {
                    return Ok(Expr::Func {
                        name: name.to_owned(),
                        args: Vec::new(),
                        result_type: OID_TEXT,
                    });
                }
            }
            let var = match resolve_returning_column(ctx, column_ref)? {
                Some(var) => var,
                None => match resolve_column_ref(ctx, column_ref) {
                    Ok(var) => var,
                    Err(error) => {
                        if matches!(error, PlannerError::UndefinedColumn { .. })
                            && let Some((level, rte)) = resolve_whole_row(ctx, column_ref)
                        {
                            return Ok(whole_row_expr(rte, level));
                        }
                        return Err(error);
                    }
                },
            };
            // `tableoid` of a plain relation is a constant; a relation with
            // inheritance children exposes it as a real subquery column.
            if var.varattno == TABLEOID_ATTNUM {
                let rte = ctx
                    .levels
                    .get(var.varlevelsup)
                    .and_then(|level| level.iter().find(|rte| rte.rte_index == var.varno));
                return match rte {
                    Some(rte) => Ok(Expr::Const(Const {
                        value: ConstValue::Number(rte.relation_oid.value().to_string()),
                        const_type: OID_OID,
                    })),
                    None => Err(PlannerError::UndefinedColumn {
                        name: var.name,
                        position: None,
                    }),
                };
            }
            Ok(Expr::Var(var))
        }
        ExprKind::Collate { expr: inner, .. } => analyze_expr(inner, ctx, allow_aggregates),
        ExprKind::Literal(literal) => Ok(literal_expr(literal)),
        ExprKind::CurrentDate => Ok(Expr::Func {
            name: "current_date".to_owned(),
            args: Vec::new(),
            result_type: OID_DATE,
        }),
        ExprKind::CurrentTime(_) => Ok(Expr::Func {
            name: "current_time".to_owned(),
            args: Vec::new(),
            result_type: OID_TIMETZ,
        }),
        ExprKind::CurrentTimestamp(_) => Ok(Expr::Func {
            name: "current_timestamp".to_owned(),
            args: Vec::new(),
            result_type: OID_TIMESTAMPTZ,
        }),
        ExprKind::LocalTime(_) => Ok(Expr::Func {
            name: "localtime".to_owned(),
            args: Vec::new(),
            result_type: OID_TIME,
        }),
        ExprKind::LocalTimestamp(_) => Ok(Expr::Func {
            name: "localtimestamp".to_owned(),
            args: Vec::new(),
            result_type: OID_TIMESTAMP,
        }),
        ExprKind::Parameter(number) => Ok(Expr::Param(Param {
            number: *number,
            param_type: OID_UNKNOWN,
        })),
        ExprKind::Unary { op, expr: inner } => {
            let analyzed = analyze_expr(inner, ctx, allow_aggregates)?;
            match op {
                sql::UnaryOp::Plus | sql::UnaryOp::Minus => {
                    let kind = if matches!(op, sql::UnaryOp::Plus) {
                        UnaryKind::Plus
                    } else {
                        UnaryKind::Minus
                    };
                    let result_type = analyzed.expr_type();
                    Ok(Expr::Unary {
                        op: kind,
                        expr: Box::new(analyzed),
                        result_type,
                    })
                }
                sql::UnaryOp::Not => {
                    let operand = analyze_boolean(analyzed, inner.span, "NOT")?;
                    Ok(Expr::Not(Box::new(operand)))
                }
                sql::UnaryOp::Other(op) => {
                    let arg_type = if analyzed.expr_type() == OID_UNKNOWN {
                        OID_TEXT
                    } else {
                        analyzed.expr_type()
                    };
                    match registry().lookup(op, &[arg_type]) {
                        Ok(def) => {
                            let result_type = def.ret;
                            Ok(Expr::Func {
                                name: op.clone(),
                                args: vec![analyzed],
                                result_type,
                            })
                        }
                        Err(_) => Err(PlannerError::TypeMismatch {
                            message: format!(
                                "operator does not exist: {} {}",
                                op,
                                type_name(analyzed.expr_type())
                            ),
                            position: position(inner.span),
                        }),
                    }
                }
            }
        }
        ExprKind::Binary { op, left, right } => {
            analyze_binary(op, left, right, expr.span, ctx, allow_aggregates)
        }
        ExprKind::IsNull {
            expr: inner,
            negated,
        } => {
            if let Some((level, rte)) = whole_row_of_sql_expr(ctx, inner)? {
                // PostgreSQL treats a whole row as NULL only when all of its
                // fields are NULL; a row value lets the executor apply that.
                let fields = rte
                    .columns
                    .iter()
                    .map(|column| Expr::Var(whole_row_var(&rte, column, level)))
                    .collect();
                return Ok(Expr::IsNull {
                    expr: Box::new(Expr::Row(fields)),
                    negated: *negated,
                });
            }
            Ok(Expr::IsNull {
                expr: Box::new(analyze_expr(inner, ctx, allow_aggregates)?),
                negated: *negated,
            })
        }
        ExprKind::IsBool {
            expr: inner,
            value,
            negated,
        } => {
            let analyzed = analyze_expr(inner, ctx, allow_aggregates)?;
            let analyzed = coerce_to(analyzed, OID_BOOL, position(inner.span))?;
            Ok(Expr::IsBool {
                expr: Box::new(analyzed),
                value: *value,
                negated: *negated,
            })
        }
        ExprKind::IsJson {
            expr: inner,
            negated,
            item_type,
            unique_keys,
        } => {
            let analyzed = analyze_expr(inner, ctx, allow_aggregates)?;
            let arg_type = analyzed.expr_type();
            if !matches!(
                arg_type,
                OID_UNKNOWN | OID_TEXT | OID_JSON | OID_JSONB | OID_BYTEA
            ) {
                return Err(PlannerError::TypeMismatch {
                    message: format!(
                        "cannot use type {} in IS JSON predicate",
                        type_name(arg_type)
                    ),
                    position: position(inner.span),
                });
            }
            let analyzed = if arg_type == OID_UNKNOWN {
                coerce_to(analyzed, OID_TEXT, position(inner.span))?
            } else {
                analyzed
            };
            let item_type = match item_type {
                None | Some(sql::JsonItemType::Value) => "value",
                Some(sql::JsonItemType::Array) => "array",
                Some(sql::JsonItemType::Object) => "object",
                Some(sql::JsonItemType::Scalar) => "scalar",
            };
            let call = Expr::Func {
                name: "pg_is_json".to_owned(),
                args: vec![
                    analyzed,
                    Expr::Const(Const {
                        value: ConstValue::String(item_type.to_owned()),
                        const_type: OID_TEXT,
                    }),
                    Expr::Const(Const {
                        value: ConstValue::Boolean(*unique_keys),
                        const_type: OID_BOOL,
                    }),
                ],
                result_type: OID_BOOL,
            };
            Ok(if *negated {
                Expr::Not(Box::new(call))
            } else {
                call
            })
        }
        ExprKind::IsDistinctFrom {
            left,
            right,
            negated,
        } => {
            let left = analyze_expr(left, ctx, allow_aggregates)?;
            let right = analyze_expr(right, ctx, allow_aggregates)?;
            let (left, right, _) = coerce_pair(left, right, position(expr.span))?;
            Ok(Expr::IsDistinctFrom {
                left: Box::new(left),
                right: Box::new(right),
                negated: *negated,
            })
        }
        ExprKind::Between {
            expr: inner,
            low,
            high,
            negated,
            symmetric,
        } => {
            let inner = analyze_expr(inner, ctx, allow_aggregates)?;
            let low = analyze_expr(low, ctx, allow_aggregates)?;
            let high = analyze_expr(high, ctx, allow_aggregates)?;
            let (inner, low, common) = coerce_pair(inner, low, position(expr.span))?;
            let high = coerce_to(high, common, position(expr.span))?;
            Ok(Expr::Between {
                expr: Box::new(inner),
                low: Box::new(low),
                high: Box::new(high),
                negated: *negated,
                symmetric: *symmetric,
            })
        }
        ExprKind::InList {
            expr: inner,
            list,
            negated,
        } => {
            if list.is_empty() {
                return Err(PlannerError::Syntax {
                    message: "IN list must not be empty".to_owned(),
                    position: position(expr.span),
                });
            }
            let mut analyzed = analyze_expr(inner, ctx, allow_aggregates)?;
            let mut items = Vec::with_capacity(list.len());
            for item in list {
                items.push(analyze_expr(item, ctx, allow_aggregates)?);
            }
            let mut common = analyzed.expr_type();
            for item in &items {
                common = common_type(common, item.expr_type()).ok_or_else(|| {
                    PlannerError::TypeMismatch {
                        message: format!(
                            "IN types {} and {} cannot be matched",
                            type_name(common),
                            type_name(item.expr_type())
                        ),
                        position: position(expr.span),
                    }
                })?;
            }
            analyzed = coerce_to(analyzed, common, position(expr.span))?;
            let items = items
                .into_iter()
                .map(|item| coerce_to(item, common, position(expr.span)))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Expr::InList {
                expr: Box::new(analyzed),
                list: items,
                negated: *negated,
            })
        }
        ExprKind::Like {
            expr: inner,
            pattern,
            escape,
            case_insensitive,
            similar,
            negated,
        } => {
            let inner = analyze_expr(inner, ctx, allow_aggregates)?;
            let pattern = analyze_expr(pattern, ctx, allow_aggregates)?;
            let inner = coerce_to(inner, OID_TEXT, position(expr.span))?;
            let pattern = coerce_to(pattern, OID_TEXT, position(expr.span))?;
            let escape = escape
                .as_ref()
                .map(|escape| {
                    let analyzed = analyze_expr(escape, ctx, allow_aggregates)?;
                    coerce_to(analyzed, OID_TEXT, position(escape.span)).map(Box::new)
                })
                .transpose()?;
            Ok(Expr::Like {
                expr: Box::new(inner),
                pattern: Box::new(pattern),
                escape,
                case_insensitive: *case_insensitive,
                similar: *similar,
                negated: *negated,
            })
        }
        ExprKind::Case(case) => analyze_case(case, ctx, allow_aggregates),
        ExprKind::Cast {
            expr: inner,
            type_name,
        } => {
            let analyzed = analyze_expr(inner, ctx, allow_aggregates)?;
            if let Some(composite) = resolve_composite_type(ctx.catalog, type_name) {
                if let Expr::Row(items) = analyzed {
                    let fields = ctx
                        .catalog
                        .composite_fields(composite)
                        .unwrap_or(&[])
                        .to_vec();
                    return coerce_row_to_composite(
                        composite.value(),
                        &fields,
                        items,
                        position(expr.span),
                    );
                }
                return Ok(crate::types::coerce_explicit_typmod(
                    analyzed,
                    OID_TEXT,
                    -1,
                ));
            }
            let target = resolve_type_name(ctx.catalog, type_name)?;
            let typmod = resolve_cast_typmod(target, type_name)?;
            Ok(crate::types::coerce_explicit_typmod(
                analyzed, target, typmod,
            ))
        }
        ExprKind::Function(call) => analyze_function(call, ctx, allow_aggregates),
        ExprKind::Coalesce(args) => {
            let args = args
                .iter()
                .map(|arg| analyze_expr(arg, ctx, allow_aggregates))
                .collect::<Result<Vec<_>, _>>()?;
            let result_type = common_type_of(&args, expr.span)?;
            let args = args
                .into_iter()
                .map(|arg| coerce_to(arg, result_type, position(expr.span)))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Expr::Coalesce { args, result_type })
        }
        ExprKind::NullIf { left, right } => {
            let left = analyze_expr(left, ctx, allow_aggregates)?;
            let right = analyze_expr(right, ctx, allow_aggregates)?;
            let (left, right, mut result_type) = coerce_pair(left, right, position(expr.span))?;
            if result_type == OID_UNKNOWN {
                // PostgreSQL resolves NULLIF(NULL,NULL) to text.
                result_type = OID_TEXT;
            }
            let left = coerce_to(left, result_type, position(expr.span))?;
            let right = coerce_to(right, result_type, position(expr.span))?;
            Ok(Expr::NullIf {
                left: Box::new(left),
                right: Box::new(right),
                result_type,
            })
        }
        ExprKind::Greatest(args) => {
            let args = args
                .iter()
                .map(|arg| analyze_expr(arg, ctx, allow_aggregates))
                .collect::<Result<Vec<_>, _>>()?;
            let result_type = common_type_of(&args, expr.span)?;
            let args = args
                .into_iter()
                .map(|arg| coerce_to(arg, result_type, position(expr.span)))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Expr::Greatest { args, result_type })
        }
        ExprKind::Least(args) => {
            let args = args
                .iter()
                .map(|arg| analyze_expr(arg, ctx, allow_aggregates))
                .collect::<Result<Vec<_>, _>>()?;
            let result_type = common_type_of(&args, expr.span)?;
            let args = args
                .into_iter()
                .map(|arg| coerce_to(arg, result_type, position(expr.span)))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Expr::Least { args, result_type })
        }
        ExprKind::Array(elements) => {
            let elements = elements
                .iter()
                .map(|element| analyze_expr(element, ctx, allow_aggregates))
                .collect::<Result<Vec<_>, _>>()?;
            let element_type = if elements.is_empty() {
                OID_UNKNOWN
            } else {
                common_type_of(&elements, expr.span)?
            };
            let elements = elements
                .into_iter()
                .map(|element| coerce_to(element, element_type, position(expr.span)))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Expr::Array {
                elements,
                element_type,
            })
        }
        ExprKind::Row(items) => Ok(Expr::Row(
            items
                .iter()
                .map(|item| analyze_expr(item, ctx, allow_aggregates))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        ExprKind::Nested(inner) => analyze_expr(inner, ctx, allow_aggregates),
        ExprKind::Interval(interval) => Ok(Expr::Const(Const {
            value: ConstValue::String(interval.value.clone()),
            const_type: OID_INTERVAL,
        })),
        ExprKind::TypedLiteral(typed) => {
            let const_type = resolve_type_name(ctx.catalog, &typed.type_name)?;
            Ok(Expr::Const(Const {
                value: ConstValue::String(typed.value.clone()),
                const_type,
            }))
        }
        ExprKind::Default => Ok(Expr::Default),
        ExprKind::InSubquery {
            expr: inner,
            subquery,
            negated,
        } => {
            let left = analyze_expr(inner, ctx, allow_aggregates)?;
            let mut sub = analyze_select_levels(ctx.catalog, subquery, &ctx.levels, &ctx.ctes)?;
            if sub.target_list.len() != 1 {
                return Err(PlannerError::Syntax {
                    message: "subquery has too many columns".to_owned(),
                    position: position(subquery.span),
                });
            }
            let common =
                common_type(left.expr_type(), sub.target_list[0].type_oid()).ok_or_else(|| {
                    PlannerError::TypeMismatch {
                        message: format!(
                            "IN types {} and {} cannot be matched",
                            type_name(left.expr_type()),
                            type_name(sub.target_list[0].type_oid())
                        ),
                        position: position(expr.span),
                    }
                })?;
            let left = coerce_to(left, common, position(expr.span))?;
            let entry = sub.target_list[0].expr.clone();
            sub.target_list[0].expr = coerce_to(entry, common, position(expr.span))?;
            Ok(Expr::InSubquery {
                expr: Box::new(left),
                subquery: Box::new(sub),
                negated: *negated,
            })
        }
        ExprKind::Subquery(subquery) => {
            let sub = analyze_select_levels(ctx.catalog, subquery, &ctx.levels, &ctx.ctes)?;
            if sub.target_list.len() != 1 {
                return Err(PlannerError::Syntax {
                    message: "subquery must return only one column".to_owned(),
                    position: position(subquery.span),
                });
            }
            Ok(Expr::ScalarSubquery(Box::new(sub)))
        }
        ExprKind::Exists(subquery) => {
            let sub = analyze_select_levels(ctx.catalog, subquery, &ctx.levels, &ctx.ctes)?;
            Ok(Expr::Exists(Box::new(sub)))
        }
        ExprKind::ArraySubquery(subquery) => {
            let sub = analyze_select_levels(ctx.catalog, subquery, &ctx.levels, &ctx.ctes)?;
            if sub.target_list.len() != 1 {
                return Err(PlannerError::Syntax {
                    message: "subquery must return only one column".to_owned(),
                    position: position(subquery.span),
                });
            }
            Ok(Expr::ArraySubquery(Box::new(sub)))
        }
        ExprKind::AnyAll(any_all) => {
            let left = analyze_expr(&any_all.left, ctx, allow_aggregates)?;
            let op = match &any_all.op {
                sql::BinaryOp::Eq => OpKind::Eq,
                sql::BinaryOp::NotEq => OpKind::NotEq,
                sql::BinaryOp::Lt => OpKind::Lt,
                sql::BinaryOp::LtEq => OpKind::LtEq,
                sql::BinaryOp::Gt => OpKind::Gt,
                sql::BinaryOp::GtEq => OpKind::GtEq,
                sql::BinaryOp::Like => OpKind::Like,
                sql::BinaryOp::NotLike => OpKind::NotLike,
                sql::BinaryOp::ILike => OpKind::ILike,
                sql::BinaryOp::NotILike => OpKind::NotILike,
                sql::BinaryOp::SimilarTo => OpKind::SimilarTo,
                sql::BinaryOp::NotSimilarTo => OpKind::NotSimilarTo,
                sql::BinaryOp::Other(symbol) => match symbol.as_str() {
                    "~" => OpKind::Regex,
                    "~*" => OpKind::IRegex,
                    "!~" => OpKind::NotRegex,
                    "!~*" => OpKind::NotIRegex,
                    _ => {
                        return Err(PlannerError::TypeMismatch {
                            message: format!("operator Other({symbol:?}) is not a comparison"),
                            position: position(expr.span),
                        });
                    }
                },
                other => {
                    return Err(PlannerError::TypeMismatch {
                        message: format!("operator {other:?} is not a comparison"),
                        position: position(expr.span),
                    });
                }
            };
            let pattern = op.pattern_function().is_some();
            let quantifier = match any_all.quantifier {
                sql::Quantifier::Any | sql::Quantifier::Some => AnyAllQuantifier::Any,
                sql::Quantifier::All => AnyAllQuantifier::All,
            };
            match &any_all.right {
                sql::AnyAllRight::Subquery(subquery) => {
                    let mut sub =
                        analyze_select_levels(ctx.catalog, subquery, &ctx.levels, &ctx.ctes)?;
                    if sub.target_list.len() != 1 {
                        return Err(PlannerError::Syntax {
                            message: "subquery has too many columns".to_owned(),
                            position: position(subquery.span),
                        });
                    }
                    let entry = sub.target_list[0].expr.clone();
                    let (left, right, _) = if pattern {
                        let left = coerce_to(left, OID_TEXT, position(expr.span))?;
                        let right = coerce_to(entry, OID_TEXT, position(expr.span))?;
                        (left, right, OID_TEXT)
                    } else {
                        coerce_pair(left, entry, position(expr.span))?
                    };
                    sub.target_list[0].expr = right;
                    Ok(Expr::AnyAllSubquery {
                        op,
                        quantifier,
                        left: Box::new(left),
                        subquery: Box::new(sub),
                    })
                }
                sql::AnyAllRight::Array(array) => {
                    let array = analyze_expr(array, ctx, allow_aggregates)?;
                    let (left, array, array_type) = if pattern {
                        let left = coerce_to(left, OID_TEXT, position(expr.span))?;
                        let array = match array {
                            Expr::Array { elements, .. } => {
                                let elements = elements
                                    .into_iter()
                                    .map(|element| {
                                        coerce_to(element, OID_TEXT, position(expr.span))
                                    })
                                    .collect::<Result<Vec<_>, _>>()?;
                                Expr::Array {
                                    elements,
                                    element_type: OID_TEXT,
                                }
                            }
                            other => coerce_to(other, OID_TEXT, position(expr.span))?,
                        };
                        (left, array, OID_TEXT)
                    } else if let Expr::Array { element_type, .. } = &array {
                        let element_type = if *element_type == OID_UNKNOWN {
                            left.expr_type()
                        } else {
                            *element_type
                        };
                        let left = coerce_to(left, element_type, position(expr.span))?;
                        (left, array, element_type)
                    } else {
                        coerce_pair(left, array, position(expr.span))?
                    };
                    Ok(Expr::AnyAllArray {
                        op,
                        quantifier,
                        left: Box::new(left),
                        array: Box::new(array),
                        array_type,
                    })
                }
            }
        }
        ExprKind::Subscript {
            expr: inner,
            lower,
            upper,
            is_slice,
        } => {
            let base = analyze_expr(inner, ctx, allow_aggregates)?;
            let lower = lower
                .as_ref()
                .map(|item| {
                    let analyzed = analyze_expr(item, ctx, allow_aggregates)?;
                    coerce_to(analyzed, OID_INT4, position(item.span)).map(Box::new)
                })
                .transpose()?;
            let upper = upper
                .as_ref()
                .map(|item| {
                    let analyzed = analyze_expr(item, ctx, allow_aggregates)?;
                    coerce_to(analyzed, OID_INT4, position(item.span)).map(Box::new)
                })
                .transpose()?;
            let base_type = base.expr_type();
            let result_type = if *is_slice {
                base_type
            } else {
                rusty_types::typeio::array_element_oid(base_type).unwrap_or(base_type)
            };
            Ok(Expr::Subscript {
                expr: Box::new(base),
                lower,
                upper,
                is_slice: *is_slice,
                result_type,
            })
        }
        ExprKind::FieldAccess { expr: inner, field } => {
            // `(t).a` on a whole-row reference is just the field column of
            // the range-table entry.
            if let Some((level, rte)) = whole_row_of_sql_expr(ctx, inner)? {
                let Some(column) = rte.column(&field.value) else {
                    return Err(PlannerError::UndefinedColumn {
                        name: field.value.clone(),
                        position: position(field.span),
                    });
                };
                return Ok(Expr::Var(whole_row_var(&rte, column, level)));
            }
            let base = analyze_expr(inner, ctx, allow_aggregates)?;
            if let Expr::JsonRecord { call, .. } = &base {
                let found = call
                    .fields
                    .iter()
                    .enumerate()
                    .find(|(_, field_def)| field_def.name == field.value)
                    .map(|(index, field_def)| (index, field_def.field_type.output_oid()));
                let Some((index, result_type)) = found else {
                    return Err(PlannerError::UndefinedColumn {
                        name: field.value.clone(),
                        position: position(field.span),
                    });
                };
                return Ok(Expr::FieldAccess {
                    expr: Box::new(base),
                    index,
                    field: field.value.clone(),
                    result_type,
                });
            }
            let composite = composite_type_of_expr(ctx, &base)
                .or_else(|| match &inner.kind {
                    ExprKind::Cast { type_name, .. } => {
                        resolve_composite_type(ctx.catalog, type_name)
                    }
                    _ => None,
                })
                .ok_or_else(|| PlannerError::TypeMismatch {
                    message: format!(
                        "cannot extract field \"{}\" from type {}",
                        field.value,
                        type_name(base.expr_type())
                    ),
                    position: position(expr.span),
                })?;
            let fields = ctx.catalog.composite_fields(composite).ok_or_else(|| {
                PlannerError::TypeMismatch {
                    message: format!(
                        "cannot extract field \"{}\" from type {}",
                        field.value,
                        type_name(base.expr_type())
                    ),
                    position: position(expr.span),
                }
            })?;
            let Some((index, (_, result_type))) = fields
                .iter()
                .enumerate()
                .find(|(_, (name, _))| *name == field.value)
            else {
                return Err(PlannerError::UndefinedColumn {
                    name: field.value.clone(),
                    position: position(field.span),
                });
            };
            let result_type = result_type.value();
            let result_type = if ctx
                .catalog
                .composite_fields(Oid::new(result_type))
                .is_some()
            {
                OID_TEXT
            } else {
                result_type
            };
            Ok(Expr::FieldAccess {
                expr: Box::new(base),
                index,
                field: field.value.clone(),
                result_type,
            })
        }
        ExprKind::Grouping(args) => {
            let mut analyzed = Vec::with_capacity(args.len());
            for arg in args {
                analyzed.push(analyze_expr(arg, ctx, false)?);
            }
            Ok(Expr::Grouping {
                args: analyzed,
                result_type: OID_INT4,
            })
        }
        ExprKind::JsonFunction(function) => analyze_json_function(function, ctx, allow_aggregates),
        ExprKind::JsonTable(_) => Err(PlannerError::Unsupported {
            feature: "JSON_TABLE".to_owned(),
            position: position(expr.span),
        }),
        ExprKind::Error => Err(PlannerError::syntax("invalid expression")),
    }
}

/// Converts a literal to a typed constant.
///
/// `B'1010'` is carried as `bit` with its digits preserved, and `X'FF'` as
/// `bytea` with its hex digits preserved.
fn literal_expr(literal: &sql::Literal) -> Expr {
    match literal {
        sql::Literal::String(value) => Expr::Const(Const {
            value: ConstValue::String(value.clone()),
            const_type: OID_UNKNOWN,
        }),
        sql::Literal::BitString(value) => Expr::Const(Const {
            value: ConstValue::String(value.clone()),
            const_type: OID_BIT,
        }),
        sql::Literal::HexString(value) => Expr::Const(Const {
            value: ConstValue::String(value.clone()),
            const_type: OID_BYTEA,
        }),
        sql::Literal::Number(value) => {
            let const_type = if value.chars().any(|c| matches!(c, '.' | 'e' | 'E')) {
                OID_NUMERIC
            } else if value.parse::<i32>().is_ok() {
                OID_INT4
            } else if value.parse::<i64>().is_ok() {
                OID_INT8
            } else {
                OID_NUMERIC
            };
            Expr::Const(Const {
                value: ConstValue::Number(value.clone()),
                const_type,
            })
        }
        sql::Literal::Boolean(value) => Expr::Const(Const {
            value: ConstValue::Boolean(*value),
            const_type: OID_BOOL,
        }),
        sql::Literal::Null => Expr::Const(Const {
            value: ConstValue::Null,
            const_type: OID_UNKNOWN,
        }),
    }
}

fn analyze_boolean(expr: Expr, span: Span, context: &str) -> Result<Expr, PlannerError> {
    let expr_type = expr.expr_type();
    if expr_type == OID_BOOL || expr_type == OID_UNKNOWN {
        coerce_to(expr, OID_BOOL, position(span))
    } else {
        Err(PlannerError::TypeMismatch {
            message: format!(
                "argument of {context} must be type boolean, not type {}",
                type_name(expr_type)
            ),
            position: position(span),
        })
    }
}

fn analyze_binary(
    op: &sql::BinaryOp,
    left: &SqlExpr,
    right: &SqlExpr,
    span: Span,
    ctx: &Ctx<'_>,
    allow_aggregates: bool,
) -> Result<Expr, PlannerError> {
    let left_expr = analyze_expr(left, ctx, allow_aggregates)?;
    let right_expr = analyze_expr(right, ctx, allow_aggregates)?;
    match op {
        sql::BinaryOp::And | sql::BinaryOp::Or => {
            let bool_op = if matches!(op, sql::BinaryOp::And) {
                BoolOp::And
            } else {
                BoolOp::Or
            };
            let left_expr = analyze_boolean(left_expr, left.span, bool_op.keyword())?;
            let right_expr = analyze_boolean(right_expr, right.span, bool_op.keyword())?;
            let mut args = Vec::new();
            flatten_bool(bool_op, left_expr, &mut args);
            flatten_bool(bool_op, right_expr, &mut args);
            Ok(Expr::Bool { op: bool_op, args })
        }
        sql::BinaryOp::Eq
        | sql::BinaryOp::NotEq
        | sql::BinaryOp::Lt
        | sql::BinaryOp::LtEq
        | sql::BinaryOp::Gt
        | sql::BinaryOp::GtEq => {
            let kind = match op {
                sql::BinaryOp::Eq => OpKind::Eq,
                sql::BinaryOp::NotEq => OpKind::NotEq,
                sql::BinaryOp::Lt => OpKind::Lt,
                sql::BinaryOp::LtEq => OpKind::LtEq,
                sql::BinaryOp::Gt => OpKind::Gt,
                _ => OpKind::GtEq,
            };
            let (left_expr, right_expr, _) = coerce_pair(left_expr, right_expr, position(span))?;
            Ok(Expr::Op {
                op: kind,
                left: Box::new(left_expr),
                right: Box::new(right_expr),
                result_type: OID_BOOL,
            })
        }
        sql::BinaryOp::Add
        | sql::BinaryOp::Sub
        | sql::BinaryOp::Mul
        | sql::BinaryOp::Div
        | sql::BinaryOp::Mod
        | sql::BinaryOp::Exp => {
            let kind = match op {
                sql::BinaryOp::Add => OpKind::Add,
                sql::BinaryOp::Sub => OpKind::Sub,
                sql::BinaryOp::Mul => OpKind::Mul,
                sql::BinaryOp::Div => OpKind::Div,
                sql::BinaryOp::Mod => OpKind::Mod,
                _ => OpKind::Exp,
            };
            let (left_expr, right_expr, result_type) = match (
                op,
                left_expr.expr_type(),
                right_expr.expr_type(),
            ) {
                (
                    sql::BinaryOp::Add,
                    OID_DATE | OID_INT4,
                    OID_DATE | OID_INT4,
                ) if left_expr.expr_type() != right_expr.expr_type() => {
                    (left_expr, right_expr, OID_DATE)
                }
                (sql::BinaryOp::Sub, OID_DATE, OID_INT4) => (left_expr, right_expr, OID_DATE),
                (sql::BinaryOp::Sub, OID_DATE, OID_DATE) => (left_expr, right_expr, OID_INT4),
                (sql::BinaryOp::Exp, _, _) => {
                    let (left_expr, right_expr, common) =
                        coerce_pair(left_expr, right_expr, position(span))?;
                    if crate::types::is_numeric(common) && common != OID_NUMERIC {
                        let left_expr = coerce_to(left_expr, OID_FLOAT8, position(span))?;
                        let right_expr = coerce_to(right_expr, OID_FLOAT8, position(span))?;
                        (left_expr, right_expr, OID_FLOAT8)
                    } else {
                        (left_expr, right_expr, common)
                    }
                }
                _ => coerce_pair(left_expr, right_expr, position(span))?,
            };
            let datetime = matches!(
                result_type,
                OID_DATE | OID_TIME | OID_TIMETZ | OID_TIMESTAMP | OID_TIMESTAMPTZ | OID_INTERVAL
            );
            if !crate::types::is_numeric(result_type) && !datetime {
                return Err(PlannerError::TypeMismatch {
                    message: format!(
                        "operator does not exist: {} {} {}",
                        type_name(left_expr.expr_type()),
                        kind.symbol(),
                        type_name(right_expr.expr_type())
                    ),
                    position: position(span),
                });
            }
            Ok(Expr::Op {
                op: kind,
                left: Box::new(left_expr),
                right: Box::new(right_expr),
                result_type,
            })
        }
        sql::BinaryOp::Like
        | sql::BinaryOp::NotLike
        | sql::BinaryOp::ILike
        | sql::BinaryOp::NotILike
        | sql::BinaryOp::SimilarTo
        | sql::BinaryOp::NotSimilarTo => {
            let negated = matches!(
                op,
                sql::BinaryOp::NotLike
                    | sql::BinaryOp::NotILike
                    | sql::BinaryOp::NotSimilarTo
            );
            let case_insensitive = matches!(op, sql::BinaryOp::ILike | sql::BinaryOp::NotILike);
            let similar = matches!(
                op,
                sql::BinaryOp::SimilarTo | sql::BinaryOp::NotSimilarTo
            );
            let left_expr = coerce_to(left_expr, OID_TEXT, position(span))?;
            let right_expr = coerce_to(right_expr, OID_TEXT, position(span))?;
            Ok(Expr::Like {
                expr: Box::new(left_expr),
                pattern: Box::new(right_expr),
                escape: None,
                case_insensitive,
                similar,
                negated,
            })
        }
        sql::BinaryOp::Other(symbol) => {
            let left_type = if left_expr.expr_type() == OID_UNKNOWN {
                OID_TEXT
            } else {
                left_expr.expr_type()
            };
            let right_type = if right_expr.expr_type() == OID_UNKNOWN {
                OID_TEXT
            } else {
                right_expr.expr_type()
            };
            match registry().lookup(symbol, &[left_type, right_type]) {
                Ok(def) => {
                    let result_type = def.ret;
                    Ok(Expr::Func {
                        name: symbol.clone(),
                        args: vec![left_expr, right_expr],
                        result_type,
                    })
                }
                Err(_) => Err(PlannerError::TypeMismatch {
                    message: format!(
                        "operator does not exist: {} {} {}",
                        type_name(left_expr.expr_type()),
                        symbol,
                        type_name(right_expr.expr_type())
                    ),
                    position: position(span),
                }),
            }
        }
    }
}

fn flatten_bool(op: BoolOp, expr: Expr, args: &mut Vec<Expr>) {
    match expr {
        Expr::Bool {
            op: inner_op,
            args: inner,
        } if inner_op == op => args.extend(inner),
        other => args.push(other),
    }
}

fn common_type_of(exprs: &[Expr], span: Span) -> Result<u32, PlannerError> {
    let mut common = OID_UNKNOWN;
    for expr in exprs {
        common =
            common_type(common, expr.expr_type()).ok_or_else(|| PlannerError::TypeMismatch {
                message: format!(
                    "CASE/COALESCE types {} and {} cannot be matched",
                    type_name(common),
                    type_name(expr.expr_type())
                ),
                position: position(span),
            })?;
    }
    if common == OID_UNKNOWN {
        // PostgreSQL resolves an all-unknown result (e.g. COALESCE(NULL,NULL))
        // to text.
        Ok(OID_TEXT)
    } else {
        Ok(common)
    }
}

fn analyze_case(
    case: &sql::CaseExpr,
    ctx: &Ctx<'_>,
    allow_aggregates: bool,
) -> Result<Expr, PlannerError> {
    let operand = match &case.operand {
        Some(operand) => Some(analyze_expr(operand, ctx, allow_aggregates)?),
        None => None,
    };
    let mut raw_whens = Vec::with_capacity(case.whens.len());
    for when in &case.whens {
        let condition = analyze_expr(&when.condition, ctx, allow_aggregates)?;
        let result = analyze_expr(&when.result, ctx, allow_aggregates)?;
        raw_whens.push((condition, result, when.span));
    }
    let else_result = match &case.else_result {
        Some(else_result) => Some(analyze_expr(else_result, ctx, allow_aggregates)?),
        None => None,
    };

    // Simple CASE (CASE x WHEN y ...) compares the operand against each WHEN
    // value. PostgreSQL resolves a single common type across the operand and
    // all WHEN values, then coerces all of them to it.
    let operand = match operand {
        Some(operand) => {
            let mut cmp_type = operand.expr_type();
            for (condition, _, span) in &raw_whens {
                cmp_type = common_type(cmp_type, condition.expr_type()).ok_or_else(|| {
                    PlannerError::TypeMismatch {
                        message: format!(
                            "CASE types {} and {} cannot be matched",
                            type_name(cmp_type),
                            type_name(condition.expr_type())
                        ),
                        position: position(*span),
                    }
                })?;
            }
            if cmp_type == OID_UNKNOWN {
                cmp_type = OID_TEXT;
            }
            Some(coerce_to(operand, cmp_type, None)?)
        }
        None => None,
    };

    let mut whens = Vec::with_capacity(raw_whens.len());
    for (condition, result, span) in raw_whens {
        let condition = match &operand {
            Some(operand) => coerce_to(condition, operand.expr_type(), position(span))?,
            None => analyze_boolean(condition, span, "CASE/WHEN")?,
        };
        whens.push((condition, result));
    }

    let mut result_type = OID_UNKNOWN;
    for (_, result) in &whens {
        result_type = common_type(result_type, result.expr_type()).ok_or_else(|| {
            PlannerError::TypeMismatch {
                message: format!(
                    "CASE types {} and {} cannot be matched",
                    type_name(result_type),
                    type_name(result.expr_type())
                ),
                position: None,
            }
        })?;
    }
    if let Some(else_result) = &else_result {
        result_type = common_type(result_type, else_result.expr_type()).ok_or_else(|| {
            PlannerError::TypeMismatch {
                message: format!(
                    "CASE types {} and {} cannot be matched",
                    type_name(result_type),
                    type_name(else_result.expr_type())
                ),
                position: None,
            }
        })?;
    }
    if result_type == OID_UNKNOWN {
        // PostgreSQL resolves an all-unknown CASE result to text.
        result_type = OID_TEXT;
    }

    let whens = whens
        .into_iter()
        .map(|(condition, result)| Ok((condition, coerce_to(result, result_type, None)?)))
        .collect::<Result<Vec<_>, PlannerError>>()?;
    let else_result = else_result
        .map(|else_result| coerce_to(else_result, result_type, None))
        .transpose()?
        .map(Box::new);
    Ok(Expr::Case {
        operand: operand.map(Box::new),
        whens,
        else_result,
        result_type,
    })
}

fn function_basename(name: &ObjectName) -> String {
    name.last()
        .map(|ident| ident.value.clone())
        .unwrap_or_default()
}

fn is_ordered_set_aggregate(name: &str) -> bool {
    matches!(name, "percentile_cont" | "percentile_disc" | "mode")
}

fn is_aggregate_name(name: &str) -> bool {
    is_ordered_set_aggregate(name)
        || matches!(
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
                | "stddev"
                | "stddev_pop"
                | "stddev_samp"
                | "variance"
                | "var_pop"
                | "var_samp"
                | "corr"
                | "covar_pop"
                | "covar_samp"
                | "json_agg"
                | "jsonb_agg"
                | "json_agg_strict"
                | "jsonb_agg_strict"
                | "json_object_agg"
                | "jsonb_object_agg"
                | "json_objectagg"
                | "json_objectagg_strict"
                | "json_arrayagg"
                | "json_arrayagg_strict"
                | "jsonb_objectagg"
                | "json_object_agg_strict"
                | "jsonb_object_agg_strict"
                | "json_object_agg_unique"
                | "jsonb_object_agg_unique"
                | "json_object_agg_unique_strict"
                | "jsonb_object_agg_unique_strict"
                | "regr_count"
                | "regr_avgx"
                | "regr_avgy"
                | "regr_sxx"
                | "regr_syy"
                | "regr_sxy"
                | "regr_slope"
                | "regr_intercept"
                | "regr_r2"
                | "xmlagg"
                | "any_value"
                | "range_agg"
                | "multirange_agg"
                | "range_intersect_agg"
        )
}

/// Aggregates that take exactly two arguments.
fn is_two_argument_aggregate(name: &str) -> bool {
    matches!(
        name,
        "string_agg"
            | "json_object_agg"
            | "jsonb_object_agg"
            | "json_objectagg"
            | "json_objectagg_strict"
            | "jsonb_objectagg"
            | "json_object_agg_strict"
            | "jsonb_object_agg_strict"
            | "json_object_agg_unique"
            | "jsonb_object_agg_unique"
            | "json_object_agg_unique_strict"
            | "jsonb_object_agg_unique_strict"
            | "corr"
            | "covar_pop"
            | "covar_samp"
            | "regr_count"
            | "regr_avgx"
            | "regr_avgy"
            | "regr_sxx"
            | "regr_syy"
            | "regr_sxy"
            | "regr_slope"
            | "regr_intercept"
            | "regr_r2"
    )
}

/// Aggregates whose arguments must be numeric.
fn aggregate_requires_numeric(name: &str) -> bool {
    matches!(
        name,
        "sum"
            | "avg"
            | "stddev"
            | "stddev_pop"
            | "stddev_samp"
            | "variance"
            | "var_pop"
            | "var_samp"
            | "corr"
            | "covar_pop"
            | "covar_samp"
            | "regr_count"
            | "regr_avgx"
            | "regr_avgy"
            | "regr_sxx"
            | "regr_syy"
            | "regr_sxy"
            | "regr_slope"
            | "regr_intercept"
            | "regr_r2"
    )
}

/// Maps a range type OID to its multirange type OID.
fn multirange_type_oid(range_type: u32) -> Option<u32> {
    match range_type {
        OID_INT4RANGE => Some(OID_INT4MULTIRANGE),
        OID_INT8RANGE => Some(OID_INT8MULTIRANGE),
        OID_NUMRANGE => Some(OID_NUMMULTIRANGE),
        OID_DATERANGE => Some(OID_DATEMULTIRANGE),
        OID_TSRANGE | OID_TSTZRANGE => Some(OID_TSMULTIRANGE),
        _ => None,
    }
}

fn aggregate_result_type(name: &str, args: &[Expr]) -> u32 {
    let arg_type = args.first().map_or(OID_UNKNOWN, Expr::expr_type);
    match name {
        "count" => OID_INT8,
        "array_agg" => {
            let element = match arg_type {
                OID_UNKNOWN | OID_VARCHAR | OID_BPCHAR => OID_TEXT,
                other => other,
            };
            rusty_types::typeio::array_type_oid(element)
                .unwrap_or(rusty_types::oid::OID_TEXT_ARRAY)
        }
        "string_agg" => OID_TEXT,
        "json_agg" | "json_agg_strict" | "json_arrayagg" | "json_arrayagg_strict"
        | "json_objectagg" | "json_objectagg_strict" | "json_object_agg"
        | "json_object_agg_strict" | "json_object_agg_unique"
        | "json_object_agg_unique_strict" => OID_JSON,
        "jsonb_agg" | "jsonb_object_agg" | "jsonb_objectagg" | "jsonb_agg_strict"
        | "jsonb_object_agg_strict" | "jsonb_object_agg_unique"
        | "jsonb_object_agg_unique_strict" => OID_JSONB,
        "sum" => match arg_type {
            OID_INT2 | OID_INT4 => OID_INT8,
            OID_INT8 | OID_NUMERIC => OID_NUMERIC,
            OID_FLOAT4 => OID_FLOAT4,
            OID_FLOAT8 => OID_FLOAT8,
            _ => OID_NUMERIC,
        },
        "avg" => {
            if matches!(arg_type, OID_FLOAT4 | OID_FLOAT8) {
                OID_FLOAT8
            } else {
                OID_NUMERIC
            }
        }
        "min" | "max" | "any_value" | "bit_and" | "bit_or" | "bit_xor" => arg_type,
        "bool_and" | "bool_or" | "every" => OID_BOOL,
        "stddev" | "stddev_pop" | "stddev_samp" | "variance" | "var_pop" | "var_samp" => {
            if matches!(arg_type, OID_FLOAT4 | OID_FLOAT8) {
                OID_FLOAT8
            } else {
                OID_NUMERIC
            }
        }
        "corr" | "covar_pop" | "covar_samp" => OID_FLOAT8,
        "xmlagg" => OID_XML,
        "range_agg" | "multirange_agg" => multirange_type_oid(arg_type).unwrap_or(arg_type),
        "range_intersect_agg" => arg_type,
        "regr_count" => OID_INT8,
        "regr_avgx" | "regr_avgy" | "regr_sxx" | "regr_syy" | "regr_sxy" | "regr_slope"
        | "regr_intercept" | "regr_r2" => OID_FLOAT8,
        _ => OID_UNKNOWN,
    }
}

fn scalar_function_type(name: &str, args: &[Expr]) -> Option<u32> {
    let builtin = match name {
        "lower" | "upper" | "initcap" | "trim" | "btrim" | "ltrim" | "rtrim" | "concat"
        | "substr" | "substring" | "replace" | "repeat" | "lpad" | "rpad" => Some(OID_TEXT),
        "length" | "char_length" | "character_length" | "octet_length" | "strpos" | "position" => {
            Some(OID_INT4)
        }
        "abs" => args.first().map(Expr::expr_type),
        "sqrt" | "exp" | "ln" | "log" | "power" | "round" | "ceil" | "floor" => Some(OID_FLOAT8),
        "now" | "current_timestamp" | "transaction_timestamp" => Some(OID_TIMESTAMPTZ),
        "current_date" => Some(OID_DATE),
        "current_time" => Some(OID_TIMETZ),
        "localtime" => Some(OID_TIME),
        "localtimestamp" => Some(OID_TIMESTAMP),
        "random" => Some(OID_FLOAT8),
        _ => None,
    };
    builtin.or_else(|| registry_function_type(name, args))
}

/// Resolves the result type of a call to a user-defined function in `catalog`.
///
/// The expander has already resolved named arguments and defaults, so the
/// call's argument count matches the declared input parameter count.
fn user_function_type(
    catalog: &Catalog,
    name: &sql::ObjectName,
    basename: &str,
    arg_count: usize,
) -> Option<u32> {
    let schema = if name.parts.len() >= 2 {
        Some(name.parts[name.parts.len() - 2].value.as_str())
    } else {
        None
    };
    let mut best: Option<&rusty_catalog::FunctionEntry> = None;
    for entry in catalog.functions() {
        if entry.kind == FunctionKind::Procedure
            || entry.name != basename
            || entry.arg_types.len() != arg_count
        {
            continue;
        }
        if let Some(schema) = schema {
            let matches = catalog
                .namespace_by_oid(entry.namespace)
                .is_ok_and(|namespace| namespace.name == schema);
            if !matches {
                continue;
            }
        }
        let replace = best.is_none_or(|existing| entry.oid.value() < existing.oid.value());
        if replace {
            best = Some(entry);
        }
    }
    best.map(|entry| entry.return_type.value())
}

/// The shared built-in function registry used for type resolution.
fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(Registry::bootstrap)
}

/// Resolves a function's result type through the built-in registry.
///
/// Untyped literals (`unknown`) match any argument type, like PostgreSQL's
/// unknown-type resolution.
fn registry_function_type(name: &str, args: &[Expr]) -> Option<u32> {
    let arg_types: Vec<u32> = args
        .iter()
        .map(|arg| match arg.expr_type() {
            OID_UNKNOWN => 0,
            other => other,
        })
        .collect();
    registry().lookup(name, &arg_types).ok().map(|def| def.ret)
}

/// Resolves the parenthesized type modifiers of a cast into its binary
/// typmod, or `-1` when the type has no modifier.
fn resolve_cast_typmod(
    target: u32,
    type_name: &TypeName,
) -> Result<i32, PlannerError> {
    if type_name.modifiers.is_empty() {
        return Ok(-1);
    }
    let mut modifiers = Vec::with_capacity(type_name.modifiers.len());
    for modifier in &type_name.modifiers {
        let text = match &modifier.kind {
            ExprKind::Literal(sql::Literal::Number(text))
            | ExprKind::Literal(sql::Literal::String(text)) => text.clone(),
            ExprKind::Nested(inner) => match &inner.kind {
                ExprKind::Literal(sql::Literal::Number(text))
                | ExprKind::Literal(sql::Literal::String(text)) => text.clone(),
                _ => {
                    return Err(PlannerError::Unsupported {
                        feature: "non-constant type modifiers".to_owned(),
                        position: position(modifier.span),
                    });
                }
            },
            _ => {
                return Err(PlannerError::Unsupported {
                    feature: "non-constant type modifiers".to_owned(),
                    position: position(modifier.span),
                });
            }
        };
        modifiers.push(text);
    }
    let refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
    rusty_types::typeio::TypeIo::typmod_in(target, &refs)
        .map_err(|error| PlannerError::Message {
            sqlstate: SqlState::DatatypeMismatch,
            message: error.message().to_owned(),
            position: position(type_name.span),
        })
}

/// Analyzes a SQL/JSON query function expression.
fn analyze_json_function(
    function: &sql::JsonFunction,
    ctx: &Ctx<'_>,
    allow_aggregates: bool,
) -> Result<Expr, PlannerError> {
    let kind = match function.kind {
        sql::JsonFunctionKind::Exists => JsonFuncKind::Exists,
        sql::JsonFunctionKind::Value => JsonFuncKind::Value,
        sql::JsonFunctionKind::Query => JsonFuncKind::Query,
    };
    let context = analyze_expr(&function.context, ctx, allow_aggregates)?;
    let path = analyze_expr(&function.path, ctx, allow_aggregates)?;
    let result_type = match kind {
        JsonFuncKind::Exists => OID_BOOL,
        JsonFuncKind::Value | JsonFuncKind::Query => match &function.returning {
            Some(type_name) => resolve_type_name(ctx.catalog, type_name)?,
            None => kind.default_returning(),
        },
    };
    let on_empty = function
        .on_empty
        .as_ref()
        .map(|behavior| analyze_json_behavior(behavior, ctx, allow_aggregates, result_type))
        .transpose()?;
    let on_error = function
        .on_error
        .as_ref()
        .map(|behavior| analyze_json_behavior(behavior, ctx, allow_aggregates, result_type))
        .transpose()?;
    Ok(Expr::JsonFunction {
        kind,
        context: Box::new(context),
        path: Box::new(path),
        on_empty,
        on_error,
        result_type,
    })
}

/// Analyzes one `ON EMPTY`/`ON ERROR` behavior.
fn analyze_json_behavior(
    behavior: &sql::JsonBehavior,
    ctx: &Ctx<'_>,
    allow_aggregates: bool,
    result_type: u32,
) -> Result<JsonBehaviorExpr, PlannerError> {
    let kind = match behavior.kind {
        sql::JsonBehaviorKind::Error => JsonBehaviorKind::Error,
        sql::JsonBehaviorKind::Null => JsonBehaviorKind::Null,
        sql::JsonBehaviorKind::Default => JsonBehaviorKind::Default,
        sql::JsonBehaviorKind::Empty => JsonBehaviorKind::Empty,
        sql::JsonBehaviorKind::EmptyArray => JsonBehaviorKind::EmptyArray,
        sql::JsonBehaviorKind::EmptyObject => JsonBehaviorKind::EmptyObject,
        sql::JsonBehaviorKind::True => JsonBehaviorKind::True,
        sql::JsonBehaviorKind::False => JsonBehaviorKind::False,
        sql::JsonBehaviorKind::Unknown => JsonBehaviorKind::Unknown,
    };
    let expr = match &behavior.expr {
        Some(expr) => {
            let analyzed = analyze_expr(expr, ctx, allow_aggregates)?;
            let coerced = match coerce_to(analyzed.clone(), result_type, position(expr.span)) {
                Ok(coerced) => coerced,
                Err(_) => crate::types::coerce_explicit(analyzed, result_type),
            };
            Some(Box::new(coerced))
        }
        None => None,
    };
    Ok(JsonBehaviorExpr { kind, expr })
}

/// Converts named arguments of a built-in function to positional order.
///
/// Returns the call unchanged when it has no named arguments.
fn resolve_builtin_named_arguments(
    call: &sql::FunctionCall,
    name: &str,
) -> Result<Option<sql::FunctionCall>, PlannerError> {
    if !call
        .args
        .iter()
        .any(|arg| matches!(arg, FunctionArg::Named { .. }))
    {
        return Ok(None);
    }
    let position = position(call.span);
    let Some(parameter_names) = rusty_funcs::function_arg_names(name) else {
        return Err(PlannerError::Message {
            sqlstate: SqlState::UndefinedFunction,
            message: format!("function {name}(...) does not exist"),
            position,
        });
    };
    match resolve_function_arguments(&call.args, parameter_names) {
        Ok(Some(args)) => Ok(Some(sql::FunctionCall {
            args,
            ..call.clone()
        })),
        Ok(None) => Ok(None),
        Err(FunctionArgError::DuplicateName(name)) => Err(PlannerError::Message {
            sqlstate: SqlState::SyntaxError,
            message: format!("argument name \"{name}\" used more than once"),
            position,
        }),
        Err(FunctionArgError::PositionalAfterNamed) => Err(PlannerError::Message {
            sqlstate: SqlState::SyntaxError,
            message: "positional argument cannot follow named argument".to_owned(),
            position,
        }),
        Err(FunctionArgError::UnknownName(argument)) => Err(PlannerError::Message {
            sqlstate: SqlState::UndefinedFunction,
            message: format!("function {name}({argument} => ...) does not exist"),
            position,
        }),
        Err(FunctionArgError::TooManyArguments | FunctionArgError::MissingArgument(_)) => {
            Err(PlannerError::Message {
                sqlstate: SqlState::UndefinedFunction,
                message: format!("function {name}(...) does not exist"),
                position,
            })
        }
    }
}

fn analyze_function(
    call: &sql::FunctionCall,
    ctx: &Ctx<'_>,
    allow_aggregates: bool,
) -> Result<Expr, PlannerError> {
    let name = function_basename(&call.name);
    let position = position(call.span);
    let resolved_call = resolve_builtin_named_arguments(call, &name)?;
    let call = resolved_call.as_ref().unwrap_or(call);

    if !call.within_group.is_empty() && is_ordered_set_aggregate(&name) {
        if call.over.is_some() {
            return Err(PlannerError::Message {
                sqlstate: SqlState::FeatureNotSupported,
                message: format!("OVER is not supported for ordered-set aggregate {name}"),
                position,
            });
        }
        return analyze_ordered_set_aggregate(call, &name, ctx, allow_aggregates);
    }

    if !call.within_group.is_empty() {
        if call.star && name == "count" {
            return Err(PlannerError::Message {
                sqlstate: SqlState::WrongObjectType,
                message: format!(
                    "{name} is not an ordered-set aggregate, so it cannot have WITHIN GROUP"
                ),
                position,
            });
        }
        let mut types = Vec::new();
        for arg in &call.args {
            types.push(type_name(
                analyze_expr(arg.expr(), ctx, allow_aggregates)?.expr_type(),
            ));
        }
        for item in &call.within_group {
            types.push(type_name(analyze_expr(&item.expr, ctx, false)?.expr_type()));
        }
        return Err(PlannerError::Message {
            sqlstate: SqlState::UndefinedFunction,
            message: format!("function {name}({}) does not exist", types.join(", ")),
            position,
        });
    }

    if let Some(over) = &call.over {
        if is_ordered_set_aggregate(&name) && call.within_group.is_empty() {
            return ordered_set_missing_within_group(call, &name, ctx);
        }
        return analyze_window_function(call, over, ctx);
    }

    if name == "grouping" {
        if call.star || call.distinct || call.filter.is_some() {
            return Err(PlannerError::Syntax {
                message: "GROUPING() takes a plain argument list".to_owned(),
                position,
            });
        }
        let mut args = Vec::new();
        for arg in &call.args {
            args.push(analyze_expr(arg.expr(), ctx, false)?);
        }
        return Ok(Expr::Grouping {
            args,
            result_type: OID_INT4,
        });
    }

    if is_ordered_set_aggregate(&name) {
        return ordered_set_missing_within_group(call, &name, ctx);
    }

    // Aggregates: count/sum/avg/min/max.
    if is_aggregate_name(&name) {
        if !allow_aggregates {
            return Err(ctx.aggregate_not_allowed(position));
        }
        if call.star && name != "count" {
            return Err(PlannerError::Syntax {
                message: format!("{name}(*) is not supported"),
                position,
            });
        }
        let arg_ctx = ctx.in_clause_no_windows(Clause::AggregateArg);
        let mut args = Vec::new();
        if !call.star {
            for arg in &call.args {
                args.push(analyze_expr(arg.expr(), &arg_ctx, false)?);
            }
        }
        let order_by = if call.order_by.is_empty() {
            Vec::new()
        } else {
            let order_by = analyze_order_by(&call.order_by, &arg_ctx, &[], false)?;
            if order_by.iter().any(|clause| clause.expr.contains_aggregate()) {
                return Err(PlannerError::Grouping {
                    message: "aggregate function calls cannot be nested".to_owned(),
                    position,
                });
            }
            order_by
        };
        let ordered_set = matches!(
            name.as_str(),
            "percentile_cont" | "percentile_disc" | "mode"
        );
        if ordered_set {
            if order_by.len() != 1 {
                return Err(PlannerError::Syntax {
                    message: format!("{name} requires WITHIN GROUP (ORDER BY ...)"),
                    position,
                });
            }
            if name == "mode" {
                if !args.is_empty() {
                    return Err(PlannerError::Syntax {
                        message: "mode() takes no direct arguments".to_owned(),
                        position,
                    });
                }
            } else if args.len() != 1 {
                return Err(PlannerError::Syntax {
                    message: format!("{name} requires exactly one direct argument"),
                    position,
                });
            }
        } else if name == "count" {
            if !call.star && args.len() != 1 {
                return Err(PlannerError::Syntax {
                    message: "count must have exactly one argument or *".to_owned(),
                    position,
                });
            }
        } else if is_two_argument_aggregate(&name) {
            if args.len() != 2 {
                return Err(PlannerError::Syntax {
                    message: format!("{name} must have exactly two arguments"),
                    position,
                });
            }
        } else if args.len() != 1 {
            return Err(PlannerError::Syntax {
                message: format!("{name} must have exactly one argument"),
                position,
            });
        }
        if aggregate_requires_numeric(&name) {
            for arg in &args {
                let arg_type = arg.expr_type();
                if !crate::types::is_numeric(arg_type) && arg_type != OID_UNKNOWN {
                    return Err(PlannerError::TypeMismatch {
                        message: format!("function {name}({}) does not exist", type_name(arg_type)),
                        position,
                    });
                }
            }
        }
        let filter = match &call.filter {
            Some(filter) => {
                let filter_ctx = ctx.in_clause_no_windows(Clause::Filter);
                let analyzed = analyze_expr(filter, &filter_ctx, false)?;
                Some(Box::new(analyze_boolean(analyzed, filter.span, "FILTER")?))
            }
            None => None,
        };
        let result_type = if name == "percentile_cont" {
            OID_FLOAT8
        } else if ordered_set {
            order_by
                .first()
                .map_or(OID_UNKNOWN, |key| key.expr.expr_type())
        } else {
            aggregate_result_type(&name, &args)
        };
        return Ok(Expr::Aggregate(AggregateExpr {
            name,
            args,
            distinct: call.distinct,
            filter,
            order_by,
            star: call.star,
            within_group: Vec::new(),
            result_type,
        }));
    }

    if !call.order_by.is_empty() {
        return Err(PlannerError::Unsupported {
            feature: format!("ORDER BY inside function \"{name}\""),
            position,
        });
    }

    // `row_to_json(t)`, `to_json(t)` and `to_jsonb(t)` on a whole-row
    // reference build a JSON object from the relation's columns.
    if matches!(name.as_str(), "row_to_json" | "to_json" | "to_jsonb")
        && !call.star
        && !call.distinct
        && call.filter.is_none()
        && call.args.len() == 1
    {
        let arg = call.args[0].expr();
        if let Some((level, rte)) = whole_row_of_sql_expr(ctx, arg)? {
            let mut args = Vec::with_capacity(rte.columns.len() * 2);
            for column in &rte.columns {
                args.push(Expr::Const(Const {
                    value: ConstValue::String(column.name.clone()),
                    const_type: OID_TEXT,
                }));
                args.push(Expr::Var(whole_row_var(&rte, column, level)));
            }
            let binary = name == "to_jsonb";
            return Ok(Expr::Func {
                name: if binary {
                    "jsonb_build_object".to_owned()
                } else {
                    "json_build_object".to_owned()
                },
                args,
                result_type: if binary { OID_JSONB } else { OID_JSON },
            });
        }
    }

    if let Some((kind, is_jsonb)) = JsonRecordKind::from_function_name(&name) {
        if matches!(kind, JsonRecordKind::ToRecord | JsonRecordKind::ToRecordSet) {
            return Err(column_definition_list_required(position));
        }
        return analyze_json_record_expr(ctx, call, kind, is_jsonb, None, allow_aggregates);
    }

    // Scalar functions.
    let mut args = Vec::new();
    for (index, arg) in call.args.iter().enumerate() {
        if call.variadic
            && index + 1 == call.args.len()
            && let rusty_sql::ast::ExprKind::Array(elements) = &arg.expr().kind
        {
            for element in elements {
                args.push(analyze_expr(element, ctx, allow_aggregates)?);
            }
            continue;
        }
        args.push(analyze_expr(arg.expr(), ctx, allow_aggregates)?);
    }
    if call.star {
        return Err(PlannerError::Syntax {
            message: format!("function {name}(*) is not supported"),
            position,
        });
    }
    if call.distinct {
        return Err(PlannerError::Unsupported {
            feature: format!("DISTINCT inside scalar function \"{name}\""),
            position,
        });
    }
    if call.filter.is_some() {
        return Err(PlannerError::Unsupported {
            feature: format!("FILTER on scalar function \"{name}\""),
            position,
        });
    }
    let lookup_types: Vec<u32> = args
        .iter()
        .map(|arg| match arg.expr_type() {
            OID_UNKNOWN => 0,
            other => other,
        })
        .collect();
    let args = match registry().lookup(&name, &lookup_types) {
        Ok(def) => {
            let mut coerced = Vec::with_capacity(args.len());
            for (index, arg) in args.into_iter().enumerate() {
                let target = def.args.get(index).copied().unwrap_or(OID_UNKNOWN);
                if target == rusty_funcs::OID_ANY || target == 0 || arg.expr_type() == target {
                    coerced.push(arg);
                } else if arg.expr_type() == OID_UNKNOWN {
                    coerced.push(coerce_to(arg, target, position)?);
                } else {
                    coerced.push(arg);
                }
            }
            coerced
        }
        Err(_) => args,
    };
    let result_type = user_function_type(&ctx.catalog, &call.name, &name, args.len())
        .or_else(|| scalar_function_type(&name, &args))
        .ok_or_else(|| PlannerError::Unsupported {
            feature: format!("function \"{name}\" (no catalog function lookup)"),
            position,
        })?;
    Ok(Expr::Func {
        name,
        args,
        result_type,
    })
}

/// Analyzes an ordered-set aggregate call (`percentile_cont(...) WITHIN
/// GROUP (ORDER BY ...)`).
///
/// The `WITHIN GROUP` expressions become the leading entries of
/// [`AggregateExpr::args`] (the order the executor's aggregate states read),
/// followed by the direct arguments; the resolved ordering with its
/// direction is preserved in [`AggregateExpr::within_group`].
fn analyze_ordered_set_aggregate(
    call: &sql::FunctionCall,
    name: &str,
    ctx: &Ctx<'_>,
    allow_aggregates: bool,
) -> Result<Expr, PlannerError> {
    let position = position(call.span);
    if !allow_aggregates {
        return Err(ctx.aggregate_not_allowed(position));
    }
    if call.star || call.distinct {
        return Err(PlannerError::Syntax {
            message: format!("{name} does not accept DISTINCT or *"),
            position,
        });
    }
    let arg_ctx = ctx.in_clause_no_windows(Clause::AggregateArg);
    let within_group = analyze_order_by(&call.within_group, &arg_ctx, &[], false)?;
    for clause in &within_group {
        if clause.expr.contains_aggregate() {
            return Err(PlannerError::Grouping {
                message: "aggregate function calls cannot be nested".to_owned(),
                position,
            });
        }
    }
    let mut direct_args = Vec::new();
    for arg in &call.args {
        direct_args.push(analyze_expr(arg.expr(), &arg_ctx, false)?);
    }
    let within_type = within_group
        .first()
        .map_or(OID_UNKNOWN, |clause| clause.expr.expr_type());
    let shape_ok = within_group.len() == 1
        && match name {
            "mode" => direct_args.is_empty(),
            "percentile_cont" | "percentile_disc" => direct_args.len() == 1,
            _ => false,
        };
    let type_ok = name != "percentile_cont"
        || crate::types::is_numeric(within_type)
        || within_type == OID_UNKNOWN;
    if !shape_ok || !type_ok {
        let mut types: Vec<String> = direct_args
            .iter()
            .map(|arg| type_name(arg.expr_type()).to_owned())
            .collect();
        types.extend(
            within_group
                .iter()
                .map(|clause| type_name(clause.expr.expr_type()).to_owned()),
        );
        return Err(PlannerError::Message {
            sqlstate: SqlState::UndefinedFunction,
            message: format!("function {name}({}) does not exist", types.join(", ")),
            position,
        });
    }
    let filter = match &call.filter {
        Some(filter) => {
            let filter_ctx = ctx.in_clause_no_windows(Clause::Filter);
            let analyzed = analyze_expr(filter, &filter_ctx, false)?;
            Some(Box::new(analyze_boolean(analyzed, filter.span, "FILTER")?))
        }
        None => None,
    };
    let mut args: Vec<Expr> = within_group
        .iter()
        .map(|clause| clause.expr.clone())
        .collect();
    args.extend(direct_args);
    let result_type = match name {
        "percentile_cont" => OID_FLOAT8,
        _ => within_type,
    };
    Ok(Expr::Aggregate(AggregateExpr {
        name: name.to_owned(),
        args,
        distinct: false,
        filter,
        star: false,
        order_by: Vec::new(),
        within_group,
        result_type,
    }))
}

/// Builds the error for an ordered-set aggregate written without `WITHIN
/// GROUP`.
fn ordered_set_missing_within_group(
    call: &sql::FunctionCall,
    name: &str,
    ctx: &Ctx<'_>,
) -> Result<Expr, PlannerError> {
    let position = position(call.span);
    if call.args.len() > 1 {
        return Err(PlannerError::Message {
            sqlstate: SqlState::WrongObjectType,
            message: format!("WITHIN GROUP is required for ordered-set aggregate {name}"),
            position,
        });
    }
    let mut types = Vec::new();
    for arg in &call.args {
        let analyzed = analyze_expr(arg.expr(), ctx, false)?;
        types.push(type_name(analyzed.expr_type()));
    }
    Err(PlannerError::Message {
        sqlstate: SqlState::UndefinedFunction,
        message: format!("function {name}({}) does not exist", types.join(", ")),
        position,
    })
}

/// Resolves and analyzes a window function call (`name(...) OVER ...`).
fn analyze_window_function(
    call: &sql::FunctionCall,
    window_ref: &sql::WindowRef,
    ctx: &Ctx<'_>,
) -> Result<Expr, PlannerError> {
    let position = position(call.span);
    if !ctx.allow_windows {
        return Err(ctx.window_not_allowed(position));
    }
    if !call.within_group.is_empty() {
        return Err(PlannerError::Message {
            sqlstate: SqlState::FeatureNotSupported,
            message: format!(
                "OVER is not supported for ordered-set aggregate {}",
                function_basename(&call.name)
            ),
            position,
        });
    }
    let name = function_basename(&call.name);
    let no_window = ctx.without_windows();
    let definitions = no_window.in_clause(Clause::WindowDefinition);
    let (partition_by, order_by_items, frame_clause) = resolve_window_spec(ctx, window_ref)?;
    let partition_by = partition_by
        .iter()
        .map(|expr| analyze_expr(expr, &definitions, true))
        .collect::<Result<Vec<_>, _>>()?;
    let order_by = analyze_order_by(&order_by_items, &definitions, &[], false)?;
    let frame = analyze_window_frame(frame_clause.as_ref(), &order_by, &definitions)?;

    if call.distinct {
        return Err(PlannerError::Unsupported {
            feature: format!("DISTINCT in window function \"{name}\""),
            position,
        });
    }
    let arguments = no_window.in_clause(Clause::WindowArg);
    let mut args = Vec::new();
    for arg in &call.args {
        args.push(analyze_expr(arg.expr(), &arguments, true)?);
    }
    let filter = match &call.filter {
        Some(filter) => {
            let filter_ctx = no_window.in_clause(Clause::Filter);
            let analyzed = analyze_expr(filter, &filter_ctx, false)?;
            Some(Box::new(analyze_boolean(analyzed, filter.span, "FILTER")?))
        }
        None => None,
    };
    let result_type =
        window_result_type(&name, &args, call.star).ok_or_else(|| PlannerError::Unsupported {
            feature: format!("window function \"{name}\""),
            position,
        })?;
    validate_window_arguments(&name, &args, call.star, position)?;
    Ok(Expr::WindowFunc(WindowFuncExpr {
        name,
        args,
        distinct: false,
        star: call.star,
        filter,
        partition_by,
        order_by,
        frame,
        result_type,
    }))
}

/// Raw parts of a resolved window specification: partition expressions,
/// order-by items and an optional frame clause.
type WindowSpecParts = (
    Vec<SqlExpr>,
    Vec<sql::OrderByItem>,
    Option<sql::WindowFrame>,
);

/// Resolves a window reference (named window or inline spec) into raw
/// partition/order/frame parts.
fn resolve_window_spec(
    ctx: &Ctx<'_>,
    window_ref: &sql::WindowRef,
) -> Result<WindowSpecParts, PlannerError> {
    match window_ref {
        sql::WindowRef::Named(name) => {
            let window = lookup_named_window(ctx, name)?;
            merge_window_spec(ctx, &window.spec, 0)
        }
        sql::WindowRef::Spec(spec) => merge_window_spec(ctx, spec, 0),
    }
}

fn lookup_named_window<'a>(
    ctx: &'a Ctx<'_>,
    name: &SqlIdent,
) -> Result<&'a sql::NamedWindow, PlannerError> {
    ctx.windows
        .iter()
        .find(|window| window.name.value == name.value)
        .ok_or_else(|| PlannerError::UndefinedObject {
            name: format!("window \"{}\"", name.value),
            position: position(name.span),
        })
}

fn merge_window_spec(
    ctx: &Ctx<'_>,
    spec: &sql::WindowSpec,
    depth: usize,
) -> Result<WindowSpecParts, PlannerError> {
    if depth > 16 {
        return Err(PlannerError::Syntax {
            message: "window definition cycles are not allowed".to_owned(),
            position: position(spec.span),
        });
    }
    let (mut partition_by, mut order_by, mut frame) = match &spec.base {
        Some(base) => {
            let window = lookup_named_window(ctx, base)?;
            merge_window_spec(ctx, &window.spec, depth + 1)?
        }
        None => (Vec::new(), Vec::new(), None),
    };
    if !spec.partition_by.is_empty() {
        partition_by = spec.partition_by.clone();
    }
    if !spec.order_by.is_empty() {
        order_by = spec.order_by.clone();
    }
    if spec.frame.is_some() {
        frame = spec.frame.clone();
    }
    Ok((partition_by, order_by, frame))
}

fn analyze_window_frame(
    frame: Option<&sql::WindowFrame>,
    order_by: &[SortGroupClause],
    ctx: &Ctx<'_>,
) -> Result<WindowFrame, PlannerError> {
    let Some(frame) = frame else {
        return Ok(WindowFrame::default_for(!order_by.is_empty()));
    };
    let mode = match frame.mode {
        sql::FrameMode::Rows => WindowFrameMode::Rows,
        sql::FrameMode::Range => WindowFrameMode::Range,
        sql::FrameMode::Groups => WindowFrameMode::Groups,
    };
    let start = analyze_frame_bound(&frame.start, ctx)?;
    let end = match &frame.end {
        Some(bound) => analyze_frame_bound(bound, ctx)?,
        None => WindowFrameBound::CurrentRow,
    };
    let position = position(frame.span);
    if matches!(start, WindowFrameBound::UnboundedFollowing) {
        return Err(PlannerError::Window {
            message: "frame start cannot be UNBOUNDED FOLLOWING".to_owned(),
            position,
        });
    }
    if matches!(end, WindowFrameBound::UnboundedPreceding) {
        return Err(PlannerError::Window {
            message: "frame end cannot be UNBOUNDED PRECEDING".to_owned(),
            position,
        });
    }
    if matches!(start, WindowFrameBound::Following(_))
        && matches!(
            end,
            WindowFrameBound::CurrentRow | WindowFrameBound::Preceding(_)
        )
    {
        return Err(PlannerError::Window {
            message: "frame starting from following row cannot have preceding rows".to_owned(),
            position,
        });
    }
    if matches!(start, WindowFrameBound::CurrentRow)
        && matches!(end, WindowFrameBound::Preceding(_))
    {
        return Err(PlannerError::Window {
            message: "frame starting from current row cannot have preceding rows".to_owned(),
            position,
        });
    }
    for bound in [&start, &end] {
        if let Some(expr) = bound.expression() {
            let mut vars = Vec::new();
            expr.collect_vars(&mut vars);
            if !vars.is_empty() {
                return Err(PlannerError::Message {
                    sqlstate: SqlState::InvalidColumnReference,
                    message: format!("argument of {} must not contain variables", mode.as_str()),
                    position,
                });
            }
        }
    }
    if mode == WindowFrameMode::Groups && order_by.is_empty() {
        return Err(PlannerError::Window {
            message: "GROUPS mode requires an ORDER BY clause".to_owned(),
            position,
        });
    }
    let has_offset = matches!(
        start,
        WindowFrameBound::Preceding(_) | WindowFrameBound::Following(_)
    ) || matches!(
        end,
        WindowFrameBound::Preceding(_) | WindowFrameBound::Following(_)
    );
    if mode == WindowFrameMode::Range && has_offset {
        if order_by.len() != 1 {
            return Err(PlannerError::Window {
                message:
                    "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column"
                        .to_owned(),
                position,
            });
        }
        validate_range_offset(order_by[0].expr.expr_type(), &start, &end, position)?;
    }
    let exclusion = match frame.exclusion.unwrap_or(sql::FrameExclusion::NoOthers) {
        sql::FrameExclusion::NoOthers => WindowFrameExclusion::NoOthers,
        sql::FrameExclusion::CurrentRow => WindowFrameExclusion::CurrentRow,
        sql::FrameExclusion::Group => WindowFrameExclusion::Group,
        sql::FrameExclusion::Ties => WindowFrameExclusion::Ties,
    };
    Ok(WindowFrame {
        mode,
        start,
        end,
        exclusion,
    })
}

/// Checks that a `RANGE` frame's ordering column and offset types have a
/// PostgreSQL `in_range` support function.
fn validate_range_offset(
    order_type: u32,
    start: &WindowFrameBound,
    end: &WindowFrameBound,
    position: Option<usize>,
) -> Result<(), PlannerError> {
    use rusty_types::oid::{
        OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_INTERVAL, OID_NUMERIC,
        OID_TIMESTAMP, OID_TIMESTAMPTZ,
    };
    let order_supported = matches!(
        order_type,
        OID_INT2
            | OID_INT4
            | OID_INT8
            | OID_NUMERIC
            | OID_FLOAT4
            | OID_FLOAT8
            | OID_DATE
            | OID_TIMESTAMP
            | OID_TIMESTAMPTZ
            | OID_INTERVAL
            | OID_UNKNOWN
    );
    if !order_supported {
        return Err(PlannerError::Message {
            sqlstate: SqlState::FeatureNotSupported,
            message: format!(
                "RANGE with offset PRECEDING/FOLLOWING is not supported for column type {}",
                type_name(order_type)
            ),
            position,
        });
    }
    let offset_types: Vec<u32> = [start, end]
        .into_iter()
        .filter_map(|bound| match bound {
            WindowFrameBound::Preceding(expr) | WindowFrameBound::Following(expr) => {
                Some(expr.expr_type())
            }
            _ => None,
        })
        .collect();
    for offset_type in offset_types {
        let offset_supported = match order_type {
            OID_INT2 | OID_INT4 | OID_INT8 => crate::types::is_integer(offset_type),
            OID_NUMERIC => crate::types::is_integer(offset_type) || offset_type == OID_NUMERIC,
            OID_FLOAT4 | OID_FLOAT8 => crate::types::is_numeric(offset_type),
            OID_DATE => {
                offset_type == OID_INT2 || offset_type == OID_INT4 || offset_type == OID_INT8
            }
            OID_TIMESTAMP | OID_TIMESTAMPTZ => offset_type == OID_INTERVAL,
            OID_INTERVAL => offset_type == OID_INTERVAL,
            _ => true,
        };
        if !offset_supported && offset_type != OID_UNKNOWN {
            return Err(PlannerError::Message {
                sqlstate: SqlState::FeatureNotSupported,
                message: format!(
                    "RANGE with offset PRECEDING/FOLLOWING is not supported for column type {} and offset type {}",
                    type_name(order_type),
                    type_name(offset_type)
                ),
                position,
            });
        }
    }
    Ok(())
}

fn analyze_frame_bound(
    bound: &sql::FrameBound,
    ctx: &Ctx<'_>,
) -> Result<WindowFrameBound, PlannerError> {
    match bound {
        sql::FrameBound::UnboundedPreceding => Ok(WindowFrameBound::UnboundedPreceding),
        sql::FrameBound::Preceding(expr) => Ok(WindowFrameBound::Preceding(Box::new(
            analyze_expr(expr, ctx, true)?,
        ))),
        sql::FrameBound::CurrentRow => Ok(WindowFrameBound::CurrentRow),
        sql::FrameBound::Following(expr) => Ok(WindowFrameBound::Following(Box::new(
            analyze_expr(expr, ctx, true)?,
        ))),
        sql::FrameBound::UnboundedFollowing => Ok(WindowFrameBound::UnboundedFollowing),
    }
}

fn validate_window_arguments(
    name: &str,
    args: &[Expr],
    star: bool,
    position: Option<usize>,
) -> Result<(), PlannerError> {
    let arity_ok = match name {
        "row_number" | "rank" | "dense_rank" | "percent_rank" | "cume_dist" => {
            !star && args.is_empty()
        }
        "ntile" => !star && args.len() == 1,
        "lag" | "lead" => !star && (1..=3).contains(&args.len()),
        "first_value" | "last_value" => !star && args.len() == 1,
        "nth_value" => !star && args.len() == 2,
        "count" => star || args.len() == 1,
        "sum" | "avg" | "min" | "max" => !star && args.len() == 1,
        _ => false,
    };
    if !arity_ok {
        return Err(PlannerError::Syntax {
            message: format!("window function {name} has the wrong number of arguments"),
            position,
        });
    }
    if matches!(name, "sum" | "avg") {
        let arg_type = args[0].expr_type();
        if !crate::types::is_numeric(arg_type) && arg_type != OID_UNKNOWN {
            return Err(PlannerError::TypeMismatch {
                message: format!("function {name}({}) does not exist", type_name(arg_type)),
                position,
            });
        }
    }
    Ok(())
}

fn window_result_type(name: &str, args: &[Expr], star: bool) -> Option<u32> {
    match name {
        "row_number" | "rank" | "dense_rank" => Some(OID_INT8),
        "percent_rank" | "cume_dist" => Some(OID_FLOAT8),
        "ntile" => Some(OID_INT4),
        "lag" | "lead" | "first_value" | "last_value" | "nth_value" => {
            args.first().map(Expr::expr_type)
        }
        "count" => {
            let _ = star;
            Some(OID_INT8)
        }
        "sum" | "avg" | "min" | "max" => Some(aggregate_result_type(name, args)),
        _ => None,
    }
}

/// Resolves a type name that refers to a composite type, if any.
fn resolve_composite_type(catalog: &Catalog, type_name: &TypeName) -> Option<Oid> {
    let words = type_name.words.join(" ");
    let entry = if let Some((schema, name)) = words.rsplit_once('.') {
        catalog
            .namespace(schema)
            .ok()
            .and_then(|namespace| catalog.type_in(namespace.oid, name).ok())
    } else {
        catalog.type_entry(&words).ok()
    }?;
    catalog.composite_fields(entry.oid).map(|_| entry.oid)
}

/// Returns the composite type OID of an analyzed expression, if known.
fn composite_type_of_expr(ctx: &Ctx<'_>, expr: &Expr) -> Option<Oid> {
    match expr {
        Expr::Var(var) => {
            if let Some(rte) = ctx
                .levels
                .get(var.varlevelsup)
                .and_then(|rtable| rtable.iter().find(|rte| rte.rte_index == var.varno))
                && rte.relation_oid.is_valid()
                && let Some(declared) = ctx
                    .catalog
                    .declared_type(rte.relation_oid, var.varattno)
                && ctx.catalog.composite_fields(declared).is_some()
            {
                return Some(declared);
            }
            let oid = Oid::new(var.var_type);
            ctx.catalog.composite_fields(oid).map(|_| oid)
        }
        Expr::Cast { target_type, .. } => {
            let oid = Oid::new(*target_type);
            ctx.catalog.composite_fields(oid).map(|_| oid)
        }
        Expr::Composite { result_type, .. } => {
            let oid = Oid::new(*result_type);
            ctx.catalog.composite_fields(oid).map(|_| oid)
        }
        other => {
            let oid = Oid::new(other.expr_type());
            ctx.catalog.composite_fields(oid).map(|_| oid)
        }
    }
}

/// Builds a composite value expression from the fields of a `ROW(...)`.
fn coerce_row_to_composite(
    composite_type: u32,
    attributes: &[(String, Oid)],
    items: Vec<Expr>,
    position: Option<usize>,
) -> Result<Expr, PlannerError> {
    if items.len() != attributes.len() {
        return Err(PlannerError::TypeMismatch {
            message: format!(
                "cannot cast type record to composite type with {} attributes: ROW has {} fields",
                attributes.len(),
                items.len()
            ),
            position,
        });
    }
    let fields = items
        .into_iter()
        .zip(attributes)
        .map(|(item, (_, type_oid))| coerce_to(item, type_oid.value(), position))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Expr::Composite {
        fields,
        result_type: composite_type,
    })
}

/// Coerces an expression to a DML target column, building a composite value
/// when the column has a composite type and the expression is a `ROW(...)`.
fn coerce_to_target_column(
    catalog: &Catalog,
    relation_oid: Oid,
    column: &ResolvedColumn,
    expr: Expr,
    position: Option<usize>,
) -> Result<Expr, PlannerError> {
    let composite = relation_oid
        .is_valid()
        .then(|| catalog.declared_type(relation_oid, column.attnum))
        .flatten()
        .filter(|oid| catalog.composite_fields(*oid).is_some());
    match expr {
        Expr::Default => Ok(Expr::Default),
        Expr::Row(items) => {
            if let Some(composite) = composite {
                let attributes = catalog.composite_fields(composite).unwrap_or(&[]);
                coerce_row_to_composite(composite.value(), attributes, items, position)
            } else {
                coerce_to(Expr::Row(items), column.type_oid, position)
            }
        }
        Expr::Composite { fields, .. } => {
            if let Some(composite) = composite {
                Ok(Expr::Composite {
                    fields,
                    result_type: composite.value(),
                })
            } else {
                coerce_to(
                    Expr::Composite {
                        fields,
                        result_type: column.type_oid,
                    },
                    column.type_oid,
                    position,
                )
            }
        }
        other => coerce_to(other, column.type_oid, position),
    }
}

/// Builds the PostgreSQL error raised when a `record`-returning function has
/// no column definition list.
fn column_definition_list_required(position: Option<usize>) -> PlannerError {
    PlannerError::Syntax {
        message: "a column definition list is required for functions returning \"record\""
            .to_owned(),
        position,
    }
}

/// Builds the descriptor for a type OID, recursing into composite fields.
fn record_field_type_from_oid(catalog: &Catalog, type_oid: u32, depth: usize) -> RecordFieldType {
    if depth < 32
        && let Some(fields) = record_fields_from_composite_type(catalog, type_oid)
        && !fields.is_empty()
    {
        return RecordFieldType::Composite { type_oid, fields };
    }
    if depth < 32
        && let Some(element_oid) = rusty_types::typeio::array_element_oid(type_oid)
    {
        return RecordFieldType::Array {
            type_oid,
            element: Box::new(record_field_type_from_oid(catalog, element_oid, depth + 1)),
        };
    }
    RecordFieldType::Scalar { type_oid }
}

/// Builds field descriptors from a composite type's catalog attributes.
fn record_fields_from_composite_type(catalog: &Catalog, type_oid: u32) -> Option<Vec<RecordField>> {
    let attributes = catalog.composite_fields(Oid::new(type_oid))?;
    Some(
        attributes
            .iter()
            .map(|(name, field_oid)| RecordField {
                name: name.clone(),
                field_type: record_field_type_from_oid(catalog, field_oid.value(), 0),
            })
            .collect(),
    )
}

/// Builds field descriptors from a range-table entry's columns.
fn record_fields_from_rte(catalog: &Catalog, rte: &RangeTblEntry) -> Vec<RecordField> {
    rte
        .columns
        .iter()
        .filter(|column| !column.hidden_from_star)
        .map(|column| {
            let type_oid = if rte.relation_oid.is_valid() {
                catalog
                    .declared_type(rte.relation_oid, column.attnum)
                    .map_or(column.type_oid, |declared| declared.value())
            } else {
                column.type_oid
            };
            RecordField {
                name: column.name.clone(),
                field_type: record_field_type_from_oid(catalog, type_oid, 0),
            }
        })
        .collect()
}

/// Builds field descriptors from a column definition list on a function alias.
fn record_fields_from_alias(
    catalog: &Catalog,
    alias: &Alias,
) -> Result<Vec<RecordField>, PlannerError> {
    if alias.columns.is_empty()
        || alias.column_types.len() != alias.columns.len()
        || alias.column_types.iter().any(Option::is_none)
    {
        return Err(column_definition_list_required(position(alias.span)));
    }
    let mut fields = Vec::with_capacity(alias.columns.len());
    for (column, type_name) in alias.columns.iter().zip(&alias.column_types) {
        let type_name = type_name.as_ref().expect("checked above");
        let field_type = record_field_type_from_type_name(catalog, type_name)?;
        fields.push(RecordField {
            name: column.value.clone(),
            field_type,
        });
    }
    Ok(fields)
}

/// Builds a field descriptor from a parsed type name in a column definition
/// list.
fn record_field_type_from_type_name(
    catalog: &Catalog,
    type_name: &TypeName,
) -> Result<RecordFieldType, PlannerError> {
    if type_name.array_dims.is_empty() {
        if let Some(composite) = resolve_composite_type(catalog, type_name) {
            return Ok(record_field_type_from_oid(catalog, composite.value(), 0));
        }
        let resolved = resolve_type_name(catalog, type_name)?;
        return Ok(record_field_type_from_oid(catalog, resolved, 0));
    }
    let element_oid = resolve_base_type_name(catalog, type_name)?;
    let array_oid = resolve_type_name(catalog, type_name)?;
    Ok(RecordFieldType::Array {
        type_oid: array_oid,
        element: Box::new(record_field_type_from_oid(catalog, element_oid, 0)),
    })
}

/// Analyzes the first argument of `*populate_record*` and returns its
/// expression plus the record's fields.
fn analyze_record_base(
    ctx: &Ctx<'_>,
    arg: &SqlExpr,
    allow_aggregates: bool,
    function_name: &str,
) -> Result<(Expr, Vec<RecordField>), PlannerError> {
    if let Some((level, rte)) = whole_row_of_sql_expr(ctx, arg)? {
        let fields = record_fields_from_rte(ctx.catalog, &rte);
        return Ok((whole_row_expr(&rte, level), fields));
    }
    let analyzed = analyze_expr(arg, ctx, allow_aggregates)?;
    if let Expr::JsonRecord { call, .. } = &analyzed {
        let fields = call.fields.clone();
        return Ok((analyzed, fields));
    }
    let composite = match &arg.kind {
        ExprKind::Cast { type_name, .. } => resolve_composite_type(ctx.catalog, type_name),
        _ => None,
    }
    .or_else(|| composite_type_of_expr(ctx, &analyzed));
    let Some(composite) = composite else {
        return Err(PlannerError::TypeMismatch {
            message: format!("first argument of {function_name} must be a row type"),
            position: position(arg.span),
        });
    };
    let fields = record_fields_from_composite_type(ctx.catalog, composite.value())
        .ok_or_else(|| PlannerError::TypeMismatch {
            message: format!("first argument of {function_name} must be a row type"),
            position: position(arg.span),
        })?;
    Ok((analyzed, fields))
}

/// Analyzes a JSON record conversion call into an [`Expr::JsonRecord`].
///
/// `alias_fields` supplies the column definition list for `*to_record*`
/// calls made from a `FROM` item; when it is absent those calls report
/// SQLSTATE `42601`.
fn analyze_json_record_expr(
    ctx: &Ctx<'_>,
    call: &sql::FunctionCall,
    kind: JsonRecordKind,
    is_jsonb: bool,
    alias_fields: Option<&Alias>,
    allow_aggregates: bool,
) -> Result<Expr, PlannerError> {
    let function_name = kind.function_name(is_jsonb);
    let resolved_call = resolve_builtin_named_arguments(call, function_name)?;
    let call = resolved_call.as_ref().unwrap_or(call);
    let expected_args = if kind.takes_base() { 2 } else { 1 };
    if call.args.len() != expected_args || call.star || call.distinct {
        return Err(PlannerError::Message {
            sqlstate: SqlState::UndefinedFunction,
            message: format!("function {function_name}(...) does not exist"),
            position: position(call.span),
        });
    }
    let (base, fields, json_arg) = if kind.takes_base() {
        let raw_base = call.args[0].expr();
        let (base_expr, fields) =
            analyze_record_base(ctx, raw_base, allow_aggregates, function_name)?;
        (Some(Box::new(base_expr)), fields, call.args[1].expr())
    } else {
        let Some(alias) = alias_fields else {
            return Err(column_definition_list_required(position(call.span)));
        };
        let fields = record_fields_from_alias(ctx.catalog, alias)?;
        (None, fields, call.args[0].expr())
    };
    let mut json = analyze_expr(json_arg, ctx, allow_aggregates)?;
    let expected = if is_jsonb { OID_JSONB } else { OID_JSON };
    if json.expr_type() == OID_UNKNOWN {
        json = coerce_to(json, expected, position(json_arg.span))?;
    }
    let result_type = if kind == JsonRecordKind::PopulateRecordValid {
        OID_BOOL
    } else {
        OID_TEXT
    };
    Ok(Expr::JsonRecord {
        call: JsonRecordCall {
            kind,
            is_jsonb,
            base,
            json: Box::new(json),
            fields,
        },
        result_type,
    })
}

/// Resolves a raw type name to a type OID.
///
/// Built-in PostgreSQL spellings are recognized directly. Names outside this
/// table are looked up in the catalog. Array dimensions wrap the resolved
/// element type in its PostgreSQL array type.
fn resolve_type_name(catalog: &Catalog, type_name: &TypeName) -> Result<u32, PlannerError> {
    let base = resolve_base_type_name(catalog, type_name)?;
    if type_name.array_dims.is_empty() {
        return Ok(base);
    }
    rusty_types::typeio::array_type_oid(base).ok_or_else(|| PlannerError::TypeMismatch {
        message: format!("type \"{}[]\" does not exist", type_name.words.join(" ")),
        position: position(type_name.span),
    })
}

/// Resolves the element type named by `type_name`, ignoring array dimensions.
fn resolve_base_type_name(catalog: &Catalog, type_name: &TypeName) -> Result<u32, PlannerError> {
    let words = type_name.words.join(" ");
    let builtin = match words.as_str() {
        "int" | "integer" | "int4" => Some(OID_INT4),
        "bigint" | "int8" => Some(OID_INT8),
        "smallint" | "int2" => Some(OID_INT2),
        "text" => Some(OID_TEXT),
        "varchar" | "character varying" => Some(OID_VARCHAR),
        "char" | "character" | "bpchar" => Some(OID_BPCHAR),
        "bool" | "boolean" => Some(OID_BOOL),
        "numeric" | "decimal" => Some(OID_NUMERIC),
        "real" | "float4" => Some(OID_FLOAT4),
        "double precision" | "float8" | "float" => Some(OID_FLOAT8),
        "date" => Some(OID_DATE),
        "timestamp" | "timestamp without time zone" => Some(OID_TIMESTAMP),
        "timestamptz" | "timestamp with time zone" => Some(OID_TIMESTAMPTZ),
        "time" | "time without time zone" => Some(OID_TIME),
        "timetz" | "time with time zone" => Some(OID_TIMETZ),
        "interval" => Some(OID_INTERVAL),
        "bytea" => Some(OID_BYTEA),
        "oid" => Some(OID_OID),
        "xid8" => Some(OID_XID8),
        "pg_lsn" => Some(OID_PG_LSN),
        "regclass" => Some(OID_REGCLASS),
        "regtype" => Some(OID_REGTYPE),
        "regproc" => Some(OID_REGPROC),
        "regprocedure" => Some(OID_REGPROCEDURE),
        "regoper" => Some(OID_REGOPER),
        "regoperator" => Some(OID_REGOPERATOR),
        "regconfig" => Some(OID_REGCONFIG),
        "regdictionary" => Some(OID_REGDICTIONARY),
        "regnamespace" => Some(OID_REGNAMESPACE),
        "regrole" => Some(OID_REGROLE),
        "regcollation" => Some(OID_REGCOLLATION),
        "inet" => Some(OID_INET),
        "cidr" => Some(OID_CIDR),
        "macaddr" => Some(OID_MACADDR),
        "macaddr8" => Some(OID_MACADDR8),
        "money" => Some(OID_MONEY),
        "xml" => Some(OID_XML),
        "bit" => Some(OID_BIT),
        "varbit" | "bit varying" => Some(OID_VARBIT),
        "int4range" => Some(3904),
        "numrange" => Some(3906),
        "tsrange" => Some(3908),
        "tstzrange" => Some(3910),
        "daterange" => Some(3912),
        "int8range" => Some(3926),
        "int4multirange" => Some(4451),
        "nummultirange" => Some(4532),
        "tsmultirange" => Some(4533),
        "tstzmultirange" => Some(4534),
        "datemultirange" => Some(4535),
        "int8multirange" => Some(4536),
        "uuid" => Some(OID_UUID),
        "json" => Some(OID_JSON),
        "jsonb" => Some(OID_JSONB),
        "jsonpath" => Some(OID_JSONPATH),
        "tsvector" => Some(OID_TSVECTOR),
        "tsquery" => Some(OID_TSQUERY),
        "name" => Some(OID_NAME),
        _ => None,
    };
    if let Some(oid) = builtin {
        return Ok(oid);
    }
    let entry = if let Some((schema, name)) = words.rsplit_once('.') {
        catalog
            .namespace(schema)
            .ok()
            .and_then(|namespace| catalog.type_in(namespace.oid, name).ok())
    } else {
        catalog.type_entry(&words).ok()
    };
    if let Some(entry) = entry {
        // User enum types keep their catalog OID so typed enum values (and
        // typed NULLs) reach enum helpers. Other user types execute as text.
        if entry.category == rusty_catalog::TypeCategory::Enum {
            return Ok(entry.oid.value());
        }
        return Ok(OID_TEXT);
    }
    Err(PlannerError::TypeMismatch {
        message: format!("type \"{words}\" does not exist"),
        position: position(type_name.span),
    })
}

// ---------------------------------------------------------------------------
// SELECT
// ---------------------------------------------------------------------------

/// Resolves `unknown`-typed output columns of a top-level `SELECT` to `text`.
///
/// PostgreSQL does this at the end of parse analysis unless the query feeds an
/// `INSERT`, where the target column type decides instead. Our executor treats
/// `unknown` as `text` already; resolving here keeps the reported row
/// description identical to PostgreSQL.
fn resolve_unknown_outputs(query: &mut SelectQuery) {
    for entry in &mut query.target_list {
        if entry.expr.expr_type() == OID_UNKNOWN {
            // Coercing from `unknown` never fails.
            if let Ok(resolved) = coerce_to(entry.expr.clone(), OID_TEXT, None) {
                entry.expr = resolved;
            }
        }
    }
}

fn analyze_select(catalog: &Catalog, stmt: &SelectStmt) -> Result<SelectQuery, PlannerError> {
    analyze_select_levels(catalog, stmt, &[], &[])
}

fn analyze_select_levels(
    catalog: &Catalog,
    stmt: &SelectStmt,
    outer: &[&[RangeTblEntry]],
    outer_ctes: &[crate::query::CteQuery],
) -> Result<SelectQuery, PlannerError> {
    let local_ctes = analyze_with_clause(catalog, stmt.with.as_ref(), outer, outer_ctes)?;
    let mut visible = outer_ctes.to_vec();
    visible.extend(local_ctes.iter().cloned());
    let mut query = match &stmt.body {
        SelectBody::Simple(simple) => analyze_simple_query(catalog, simple, outer, &visible)?,
        SelectBody::Nested(inner) => analyze_select_levels(catalog, inner, outer, &visible)?,
        SelectBody::SetOp(op) => analyze_set_operation(catalog, op, outer, &visible)?,
        SelectBody::Values { rows, span } => analyze_values(catalog, rows, *span, outer, &visible)?,
    };
    apply_select_tail(catalog, stmt, &mut query, outer, &visible)?;
    finalize_ctes(local_ctes, &mut query);
    Ok(query)
}

/// Analyzes one `SELECT ... FROM ... WHERE ... GROUP BY ... HAVING ...`
/// body, without the trailing `ORDER BY`/`LIMIT`/`OFFSET`.
fn analyze_simple_query(
    catalog: &Catalog,
    simple: &sql::SimpleSelect,
    outer: &[&[RangeTblEntry]],
    ctes: &[crate::query::CteQuery],
) -> Result<SelectQuery, PlannerError> {
    let mut rtable = Vec::new();
    let jointree = analyze_from_items(catalog, &simple.from, &mut rtable, outer, ctes)?;
    let mut ctx = Ctx::new(catalog, &rtable, outer);
    ctx.windows = simple.window.clone();
    ctx.ctes = ctes.to_vec();

    let target_list = analyze_target_list(&simple.targets, &ctx, Some(&jointree), true)?;

    let where_clause = match &simple.selection {
        Some(selection) => {
            let where_ctx = ctx.in_clause_no_windows(Clause::Where);
            let analyzed = analyze_expr(selection, &where_ctx, false)?;
            Some(analyze_boolean(analyzed, selection.span, "WHERE")?)
        }
        None => None,
    };

    let (group_by, grouping_sets) = if simple.group_by.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let group_ctx = ctx.in_clause_no_windows(Clause::GroupBy);
        analyze_group_by(&simple.group_by, &group_ctx, &target_list)?
    };

    let having = match &simple.having {
        Some(having) => {
            let having_ctx = ctx.in_clause_no_windows(Clause::Having);
            let analyzed = analyze_expr(having, &having_ctx, true)?;
            Some(analyze_boolean(analyzed, having.span, "HAVING")?)
        }
        None => None,
    };

    validate_grouping(&target_list, &having, &group_by, &rtable)?;

    let mut distinct_on = Vec::new();
    let distinct = match &simple.distinct {
        None => false,
        Some(distinct) => {
            if let Some(exprs) = &distinct.on {
                let distinct_ctx = ctx.in_clause(Clause::DistinctOn);
                for expr in exprs {
                    distinct_on.push(analyze_distinct_on_expression(
                        expr,
                        &distinct_ctx,
                        &target_list,
                    )?);
                }
            }
            true
        }
    };

    prune_inheritance(catalog, &mut rtable, &where_clause)?;

    Ok(SelectQuery {
        rtable,
        jointree,
        target_list,
        where_clause,
        group_by,
        grouping_sets,
        having,
        sort_clause: Vec::new(),
        limit: None,
        offset: None,
        distinct,
        distinct_on,
        set_op: None,
        values: None,
        ctes: Vec::new(),
    })
}

/// Analyzes the trailing `ORDER BY`/`LIMIT`/`OFFSET` of a select statement
/// and validates `DISTINCT ON` against the sort keys.
fn apply_select_tail(
    catalog: &Catalog,
    stmt: &SelectStmt,
    query: &mut SelectQuery,
    outer: &[&[RangeTblEntry]],
    ctes: &[crate::query::CteQuery],
) -> Result<(), PlannerError> {
    let sort_clause = if query.set_op.is_some() {
        analyze_setop_order_by(catalog, outer, &stmt.order_by, &query.target_list)?
    } else if stmt.order_by.is_empty() {
        Vec::new()
    } else {
        let mut ctx = Ctx::new(catalog, &query.rtable, outer);
        ctx.ctes = ctes.to_vec();
        let order_ctx = ctx.in_clause(Clause::OrderBy);
        analyze_order_by(&stmt.order_by, &order_ctx, &query.target_list, true)?
    };
    let sort_has_aggregate = sort_clause
        .iter()
        .any(|clause| clause.expr.contains_aggregate());
    if query.group_by.is_empty()
        && query.having.is_none()
        && sort_has_aggregate
        && !query
            .target_list
            .iter()
            .any(|entry| entry.expr.contains_aggregate())
    {
        // An aggregate in ORDER BY alone still makes the query grouped, so
        // the target list has to satisfy the grouping rules as well.
        let mut used = Vec::new();
        for entry in &query.target_list {
            entry.expr.collect_non_aggregate_vars(&mut used);
        }
        check_grouped_columns(&used, &query.group_by, &query.rtable)?;
    }
    if !query.group_by.is_empty()
        || query.having.is_some()
        || sort_has_aggregate
        || query
            .target_list
            .iter()
            .any(|entry| entry.expr.contains_aggregate())
    {
        validate_sort_grouping(&sort_clause, &query.group_by, &query.rtable)?;
    }
    if query.distinct && query.distinct_on.is_empty() {
        for (clause, item) in sort_clause.iter().zip(&stmt.order_by) {
            if !query
                .target_list
                .iter()
                .any(|entry| entry.expr == clause.expr)
            {
                return Err(PlannerError::InvalidColumnReference {
                    message: "for SELECT DISTINCT, ORDER BY expressions must appear in select list"
                        .to_owned(),
                    position: position(item.span),
                });
            }
        }
    }
    if !query.distinct_on.is_empty() {
        let matches_prefix = sort_clause.len() >= query.distinct_on.len()
            && query
                .distinct_on
                .iter()
                .zip(&sort_clause)
                .all(|(on, sort)| *on == sort.expr);
        if !matches_prefix {
            return Err(PlannerError::InvalidColumnReference {
                message: "SELECT DISTINCT ON expressions must match initial ORDER BY expressions"
                    .to_owned(),
                position: stmt.order_by.first().and_then(|item| position(item.span)),
            });
        }
    }
    query.sort_clause = sort_clause;
    query.limit = stmt.limit.as_ref().map(analyze_limit).transpose()?;
    query.offset = stmt.offset.as_ref().map(analyze_limit).transpose()?;
    Ok(())
}

/// Analyzes the `ORDER BY` of a set operation.
///
/// PostgreSQL resolves names against the set operation's output columns only:
/// ordinals and bare output-column names are allowed, while any other
/// expression is rejected with `0A000`.
fn analyze_setop_order_by(
    catalog: &Catalog,
    outer: &[&[RangeTblEntry]],
    items: &[sql::OrderByItem],
    target_list: &[TargetEntry],
) -> Result<Vec<SortGroupClause>, PlannerError> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let columns = target_list
        .iter()
        .enumerate()
        .map(|(offset, entry)| ResolvedColumn {
            name: entry.name.clone(),
            attnum: i16::try_from(offset + 1).unwrap_or(i16::MAX),
            type_oid: entry.type_oid(),
            not_null: false,
            hidden_from_star: false,
        })
        .collect();
    let rtable = vec![RangeTblEntry {
        rte_index: 1,
        alias: String::new(),
        relation_name: String::new(),
        namespace_name: String::new(),
        relation_oid: Oid::INVALID,
        relkind: RelKind::Table,
        columns,
        subquery: None,
        cte: None,
        function: None,
    }];
    let ctx = Ctx::new(catalog, &rtable, outer);
    let ctx = ctx.in_clause(Clause::OrderBy);
    let sort_clause = analyze_order_by(items, &ctx, target_list, true)?;
    for (clause, item) in sort_clause.iter().zip(items) {
        if !target_list.iter().any(|entry| entry.expr == clause.expr) {
            return Err(PlannerError::Message {
                sqlstate: SqlState::FeatureNotSupported,
                message: "invalid UNION/INTERSECT/EXCEPT ORDER BY clause".to_owned(),
                position: position(item.span),
            });
        }
    }
    Ok(sort_clause)
}

/// Analyzes a `UNION`/`INTERSECT`/`EXCEPT` body.
fn analyze_set_operation(
    catalog: &Catalog,
    operation: &sql::SetOperation,
    outer: &[&[RangeTblEntry]],
    ctes: &[crate::query::CteQuery],
) -> Result<SelectQuery, PlannerError> {
    let mut left = analyze_select_body(catalog, &operation.left, outer, ctes)?;
    let mut right = analyze_select_body(catalog, &operation.right, outer, ctes)?;
    if left.target_list.len() != right.target_list.len() {
        return Err(PlannerError::Syntax {
            message: format!(
                "each {} query must have the same number of columns",
                set_operation_name(operation.op)
            ),
            position: position(operation.span),
        });
    }
    let mut target_list = left.target_list.clone();
    let mut common_types = Vec::with_capacity(target_list.len());
    for (left_entry, right_entry) in target_list.iter_mut().zip(right.target_list.iter_mut()) {
        let common =
            common_type(left_entry.type_oid(), right_entry.type_oid()).ok_or_else(|| {
                PlannerError::TypeMismatch {
                    message: format!(
                        "{} types {} and {} cannot be matched",
                        set_operation_name(operation.op),
                        type_name(left_entry.type_oid()),
                        type_name(right_entry.type_oid())
                    ),
                    position: position(operation.span),
                }
            })?;
        // Every column of a set operation starts out as `unknown` when both
        // sides are untyped literals; PostgreSQL resolves those to `text`.
        let common = if common == OID_UNKNOWN {
            OID_TEXT
        } else {
            common
        };
        left_entry.expr = coerce_to(left_entry.expr.clone(), common, None)?;
        right_entry.expr = coerce_to(right_entry.expr.clone(), common, None)?;
        common_types.push(common);
    }
    for (query, types) in [(&mut left, &common_types), (&mut right, &common_types)] {
        if let Some(rows) = &mut query.values {
            for row in rows {
                for (expr, common) in row.iter_mut().zip(types.iter()) {
                    *expr = coerce_to(expr.clone(), *common, None)?;
                }
            }
        }
    }
    let op = match operation.op {
        sql::SetOperator::Union => crate::query::SetOperationKind::Union,
        sql::SetOperator::Intersect => crate::query::SetOperationKind::Intersect,
        sql::SetOperator::Except => crate::query::SetOperationKind::Except,
    };
    left.target_list = target_list.clone();
    Ok(SelectQuery {
        rtable: Vec::new(),
        jointree: JoinTree::Empty,
        target_list: target_list.clone(),
        where_clause: None,
        group_by: Vec::new(),
        grouping_sets: Vec::new(),
        having: None,
        sort_clause: Vec::new(),
        limit: None,
        offset: None,
        distinct: false,
        distinct_on: Vec::new(),
        set_op: Some(Box::new(crate::query::SetOperation {
            op,
            all: operation.all,
            left: Box::new(left),
            right: Box::new(right),
            target_list,
        })),
        values: None,
        ctes: Vec::new(),
    })
}

fn analyze_select_body(
    catalog: &Catalog,
    body: &sql::SelectBody,
    outer: &[&[RangeTblEntry]],
    ctes: &[crate::query::CteQuery],
) -> Result<SelectQuery, PlannerError> {
    match body {
        sql::SelectBody::Simple(simple) => analyze_simple_query(catalog, simple, outer, ctes),
        sql::SelectBody::Nested(stmt) => analyze_select_levels(catalog, stmt, outer, ctes),
        sql::SelectBody::SetOp(operation) => analyze_set_operation(catalog, operation, outer, ctes),
        sql::SelectBody::Values { rows, span } => analyze_values(catalog, rows, *span, outer, ctes),
    }
}

/// Analyzes a `VALUES (...), (...)` query body.
fn analyze_values(
    catalog: &Catalog,
    rows: &[Vec<SqlExpr>],
    span: Span,
    outer: &[&[RangeTblEntry]],
    ctes: &[crate::query::CteQuery],
) -> Result<SelectQuery, PlannerError> {
    if rows.is_empty() {
        return Err(PlannerError::Syntax {
            message: "VALUES lists must not be empty".to_owned(),
            position: position(span),
        });
    }
    let width = rows[0].len();
    for row in &rows[1..] {
        if row.len() != width {
            return Err(PlannerError::Syntax {
                message: "VALUES lists must all be the same length".to_owned(),
                position: row
                    .first()
                    .map_or_else(|| position(span), |expr| position(expr.span)),
            });
        }
    }
    let mut ctx = Ctx::new(catalog, &[], outer);
    ctx.ctes = ctes.to_vec();
    ctx.clause = Clause::Values;
    ctx.allow_windows = false;
    let mut analyzed_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let mut analyzed = Vec::with_capacity(row.len());
        for expr in row {
            analyzed.push(analyze_expr(expr, &ctx, false)?);
        }
        analyzed_rows.push(analyzed);
    }
    let mut common_types = vec![OID_UNKNOWN; width];
    for row in &analyzed_rows {
        for (index, expr) in row.iter().enumerate() {
            let common = common_type(common_types[index], expr.expr_type()).ok_or_else(|| {
                PlannerError::TypeMismatch {
                    message: format!(
                        "VALUES types {} and {} cannot be matched",
                        type_name(common_types[index]),
                        type_name(expr.expr_type())
                    ),
                    position: position(span),
                }
            })?;
            common_types[index] = common;
        }
    }
    for common in &mut common_types {
        if *common == OID_UNKNOWN {
            *common = OID_TEXT;
        }
    }
    let mut coerced_rows = Vec::with_capacity(analyzed_rows.len());
    for row in analyzed_rows {
        let mut coerced = Vec::with_capacity(width);
        for (expr, common) in row.into_iter().zip(&common_types) {
            coerced.push(coerce_to(expr, *common, position(span))?);
        }
        coerced_rows.push(coerced);
    }
    let target_list = common_types
        .iter()
        .enumerate()
        .map(|(index, type_oid)| {
            let name = format!("column{}", index + 1);
            TargetEntry {
                resno: index + 1,
                name: name.clone(),
                expr: Expr::Var(Var {
                    varno: 1,
                    varattno: i16::try_from(index + 1).unwrap_or(i16::MAX),
                    relation: String::new(),
                    name,
                    var_type: *type_oid,
                    varlevelsup: 0,
                }),
            }
        })
        .collect();
    Ok(SelectQuery {
        rtable: Vec::new(),
        jointree: JoinTree::Empty,
        target_list,
        where_clause: None,
        group_by: Vec::new(),
        grouping_sets: Vec::new(),
        having: None,
        sort_clause: Vec::new(),
        limit: None,
        offset: None,
        distinct: false,
        distinct_on: Vec::new(),
        set_op: None,
        values: Some(coerced_rows),
        ctes: Vec::new(),
    })
}

/// Analyzes a `WITH` clause into CTE entries.
///
/// A recursive CTE whose body is a set operation is analyzed seed-first so
/// that its own name is visible in the recursive branch.
fn analyze_with_clause(
    catalog: &Catalog,
    with: Option<&sql::WithClause>,
    outer_levels: &[&[RangeTblEntry]],
    outer_ctes: &[crate::query::CteQuery],
) -> Result<Vec<crate::query::CteQuery>, PlannerError> {
    let Some(with) = with else {
        return Ok(Vec::new());
    };
    let mut result: Vec<crate::query::CteQuery> = Vec::new();
    for cte in &with.ctes {
        if result
            .iter()
            .any(|existing| existing.name == cte.name.value)
        {
            return Err(PlannerError::Message {
                sqlstate: SqlState::DuplicateAlias,
                message: format!(
                    "WITH query name \"{}\" specified more than once",
                    cte.name.value
                ),
                position: position(cte.name.span),
            });
        }
        let index = outer_ctes.len() + result.len();
        let mut visible = outer_ctes.to_vec();
        visible.extend(result.iter().cloned());
        let mut recursive = false;

        if with.recursive {
            if let Statement::Select(select) = &*cte.query {
                if let SelectBody::SetOp(operation) = &select.body {
                    let seed =
                        analyze_select_body(catalog, &operation.left, outer_levels, &visible)?;
                    let columns = cte_columns(cte, &seed)?;
                    visible.push(crate::query::CteQuery {
                        index,
                        name: cte.name.value.clone(),
                        columns,
                        query: Box::new(seed),
                        materialized: false,
                        explicit: cte.materialized,
                        recursive: true,
                        seed_only: true,
                        references: 0,
                    });
                    recursive = true;
                }
            }
        }

        let analyzed = match &*cte.query {
            Statement::Select(select) => {
                analyze_select_levels(catalog, select, outer_levels, &visible)?
            }
            other => {
                return Err(PlannerError::Unsupported {
                    feature: format!(
                        "{} in a common table expression",
                        statement_type_name(other)
                    ),
                    position: position(other.span()),
                });
            }
        };
        let columns = cte_columns(cte, &analyzed)?;
        result.push(crate::query::CteQuery {
            index,
            name: cte.name.value.clone(),
            columns,
            query: Box::new(analyzed),
            materialized: cte.materialized.unwrap_or(false),
            explicit: cte.materialized,
            recursive,
            seed_only: false,
            references: 0,
        });
    }
    Ok(result)
}

fn cte_columns(
    cte: &sql::CommonTableExpr,
    query: &SelectQuery,
) -> Result<Vec<ResolvedColumn>, PlannerError> {
    if cte.columns.is_empty() {
        return Ok(query
            .target_list
            .iter()
            .enumerate()
            .map(|(offset, entry)| ResolvedColumn {
                name: entry.name.clone(),
                attnum: i16::try_from(offset + 1).unwrap_or(i16::MAX),
                type_oid: entry.type_oid(),
                not_null: false,
                hidden_from_star: false,
            })
            .collect());
    }
    if cte.columns.len() > query.target_list.len() {
        return Err(PlannerError::InvalidColumnReference {
            message: format!(
                "table \"{}\" has {} columns available but {} columns specified",
                cte.name.value,
                query.target_list.len(),
                cte.columns.len()
            ),
            position: position(cte.span),
        });
    }
    Ok(cte
        .columns
        .iter()
        .enumerate()
        .map(|(offset, ident)| ResolvedColumn {
            name: ident.value.clone(),
            attnum: i16::try_from(offset + 1).unwrap_or(i16::MAX),
            type_oid: query.target_list[offset].type_oid(),
            not_null: false,
            hidden_from_star: false,
        })
        .collect())
}

/// Counts CTE references and applies the materialization heuristic
/// (`MATERIALIZED`/`NOT MATERIALIZED` hints override it; without a hint a CTE
/// referenced more than once is materialized).
fn finalize_ctes(mut ctes: Vec<crate::query::CteQuery>, query: &mut SelectQuery) {
    let mut counts: std::collections::BTreeMap<usize, usize> = std::collections::BTreeMap::new();
    count_cte_references_in_query(query, &mut counts);
    finalize_ctes_list(&mut ctes, &counts);
    apply_cte_materialization_in_query(query, &ctes);
    query.ctes = ctes;
}

/// Applies the reference counts to a CTE list.
fn finalize_ctes_list(
    ctes: &mut [crate::query::CteQuery],
    counts: &std::collections::BTreeMap<usize, usize>,
) {
    for cte in ctes {
        let references = counts.get(&cte.index).copied().unwrap_or(0);
        cte.references = references;
        cte.materialized = if cte.recursive {
            true
        } else {
            cte.explicit.unwrap_or(references > 1)
        };
    }
}

fn count_cte_references_in_rtable(
    rtable: &[RangeTblEntry],
    counts: &mut std::collections::BTreeMap<usize, usize>,
) {
    for rte in rtable {
        if let Some(cte) = &rte.cte {
            *counts.entry(cte.index).or_default() += 1;
        }
        if let Some(subquery) = &rte.subquery {
            count_cte_references_in_query(subquery, counts);
        }
    }
}

fn count_cte_references_in_expr(
    expr: &Expr,
    counts: &mut std::collections::BTreeMap<usize, usize>,
) {
    let mut subqueries = Vec::new();
    expr.collect_subqueries(&mut subqueries);
    for (subquery, _) in subqueries {
        count_cte_references_in_query(subquery, counts);
    }
}

fn count_cte_references_in_query(
    query: &SelectQuery,
    counts: &mut std::collections::BTreeMap<usize, usize>,
) {
    count_cte_references_in_rtable(&query.rtable, counts);
    for entry in &query.target_list {
        count_cte_references_in_expr(&entry.expr, counts);
    }
    if let Some(where_clause) = &query.where_clause {
        count_cte_references_in_expr(where_clause, counts);
    }
    for expr in &query.group_by {
        count_cte_references_in_expr(expr, counts);
    }
    if let Some(having) = &query.having {
        count_cte_references_in_expr(having, counts);
    }
    for clause in &query.sort_clause {
        count_cte_references_in_expr(&clause.expr, counts);
    }
    for expr in &query.distinct_on {
        count_cte_references_in_expr(expr, counts);
    }
    if let Some(rows) = &query.values {
        for row in rows {
            for expr in row {
                count_cte_references_in_expr(expr, counts);
            }
        }
    }
    if let Some(set_op) = &query.set_op {
        count_cte_references_in_query(&set_op.left, counts);
        count_cte_references_in_query(&set_op.right, counts);
    }
}

fn count_cte_references_in_merge(
    query: &MergeQuery,
    counts: &mut std::collections::BTreeMap<usize, usize>,
) {
    count_cte_references_in_expr(&query.on, counts);
    for when in &query.whens {
        if let Some(condition) = &when.condition {
            count_cte_references_in_expr(condition, counts);
        }
        match &when.action {
            MergeActionPlan::Update(assignments) => {
                for assignment in assignments {
                    count_cte_references_in_expr(&assignment.value, counts);
                }
            }
            MergeActionPlan::Insert { values, .. } => {
                for value in values {
                    count_cte_references_in_expr(value, counts);
                }
            }
            MergeActionPlan::Delete | MergeActionPlan::DoNothing => {}
        }
    }
    for entry in &query.returning {
        count_cte_references_in_expr(&entry.expr, counts);
    }
}

fn apply_cte_materialization(rtable: &mut [RangeTblEntry], ctes: &[crate::query::CteQuery]) {
    for rte in rtable {
        if let Some(reference) = &mut rte.cte {
            if let Some(cte) = ctes.iter().find(|cte| cte.index == reference.index) {
                reference.materialized = cte.materialized;
                reference.recursive = cte.recursive;
            }
        }
        if let Some(subquery) = &mut rte.subquery {
            apply_cte_materialization_in_query(subquery, ctes);
        }
    }
}

fn apply_cte_materialization_in_query(query: &mut SelectQuery, ctes: &[crate::query::CteQuery]) {
    apply_cte_materialization(&mut query.rtable, ctes);
    if let Some(set_op) = &mut query.set_op {
        apply_cte_materialization_in_query(&mut set_op.left, ctes);
        apply_cte_materialization_in_query(&mut set_op.right, ctes);
    }
}

fn set_operation_name(op: sql::SetOperator) -> &'static str {
    match op {
        sql::SetOperator::Union => "UNION",
        sql::SetOperator::Intersect => "INTERSECT",
        sql::SetOperator::Except => "EXCEPT",
    }
}

fn analyze_target_list(
    items: &[SelectItem],
    ctx: &Ctx<'_>,
    jointree: Option<&JoinTree>,
    allow_aggregates: bool,
) -> Result<Vec<TargetEntry>, PlannerError> {
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        match &item.kind {
            SelectItemKind::Wildcard { qualifier } => {
                if let Some(returning) = ctx.returning {
                    if let Some(is_new) = returning_star_side(qualifier) {
                        let varno = if is_new == returning.default_new { 1 } else { 2 };
                        expand_returning_star(ctx, varno, is_new, &mut entries)?;
                        continue;
                    }
                }
                expand_star(qualifier, ctx.rtable(), jointree, &mut entries)?;
            }
            SelectItemKind::Expr(expr) => {
                let analyzed = analyze_expr(expr, ctx, allow_aggregates)?;
                let name = match &item.alias {
                    Some(alias) => alias.value.clone(),
                    None => output_name_for(&analyzed, expr),
                };
                entries.push(TargetEntry {
                    resno: 0,
                    name,
                    expr: analyzed,
                });
            }
        }
    }
    for (index, entry) in entries.iter_mut().enumerate() {
        entry.resno = index + 1;
    }
    Ok(entries)
}

/// One column selected by a star expansion, in output order.
struct StarColumn<'a> {
    rte_index: usize,
    column: &'a ResolvedColumn,
}

/// Computes the unqualified `*` column order of a join tree.
///
/// PostgreSQL puts the columns merged by each `JOIN ... USING` first, in the
/// order they are listed in the `USING` clause, then the remaining columns of
/// the left input and then of the right input. Recursing over the join tree
/// produces that order for nested joins as well; columns hidden by a `USING`
/// clause are already omitted from their leaf.
fn star_columns<'a>(tree: &JoinTree, rtable: &'a [RangeTblEntry]) -> Vec<StarColumn<'a>> {
    match tree {
        JoinTree::Empty => Vec::new(),
        JoinTree::RangeTblRef(index) => rtable
            .iter()
            .find(|rte| rte.rte_index == *index)
            .map(|rte| {
                rte.columns
                    .iter()
                    .filter(|column| !column.hidden_from_star)
                    .map(|column| StarColumn {
                        rte_index: *index,
                        column,
                    })
                    .collect()
            })
            .unwrap_or_default(),
        JoinTree::Join(node) => {
            let mut left = star_columns(&node.left, rtable);
            let mut right = star_columns(&node.right, rtable);
            let mut merged = Vec::new();
            for name in &node.using_columns {
                if let Some(index) = left.iter().position(|star| star.column.name == *name) {
                    merged.push(left.remove(index));
                    if let Some(index) = right.iter().position(|star| star.column.name == *name) {
                        right.remove(index);
                    }
                } else if let Some(index) = right.iter().position(|star| star.column.name == *name)
                {
                    merged.push(right.remove(index));
                }
            }
            merged.extend(left);
            merged.extend(right);
            merged
        }
    }
}

/// Returns whether an `OLD.*`/`NEW.*` qualifier names the new row.
fn returning_star_side(qualifier: &Option<ObjectName>) -> Option<bool> {
    let name = qualifier.as_ref()?;
    if name.parts.len() != 1 {
        return None;
    }
    let part = &name.parts[0];
    if part.quoted {
        return None;
    }
    if part.value.eq_ignore_ascii_case("old") {
        Some(false)
    } else if part.value.eq_ignore_ascii_case("new") {
        Some(true)
    } else {
        None
    }
}

/// Expands `OLD.*` or `NEW.*` into one target entry per target-relation
/// column.
fn expand_returning_star(
    ctx: &Ctx<'_>,
    varno: usize,
    is_new: bool,
    entries: &mut Vec<TargetEntry>,
) -> Result<(), PlannerError> {
    let rte = ctx
        .rtable()
        .iter()
        .find(|rte| rte.rte_index == 1)
        .or_else(|| ctx.rtable().first())
        .ok_or_else(|| PlannerError::Syntax {
            message: "RETURNING OLD/NEW requires a target relation".to_owned(),
            position: None,
        })?;
    for column in &rte.columns {
        if column.hidden_from_star && column.name == "tableoid" {
            continue;
        }
        entries.push(TargetEntry {
            resno: 0,
            name: column.name.clone(),
            expr: Expr::Var(Var {
                varno,
                relation: if is_new {
                    "new".to_owned()
                } else {
                    "old".to_owned()
                },
                varattno: column.attnum,
                name: column.name.clone(),
                var_type: column.type_oid,
                varlevelsup: 0,
            }),
        });
    }
    Ok(())
}

fn expand_star(
    qualifier: &Option<ObjectName>,
    rtable: &[RangeTblEntry],
    jointree: Option<&JoinTree>,
    entries: &mut Vec<TargetEntry>,
) -> Result<(), PlannerError> {
    if rtable.is_empty() {
        return Err(PlannerError::Syntax {
            message: "SELECT * with no tables specified is not valid".to_owned(),
            position: None,
        });
    }
    if qualifier.is_none() {
        let ordered: Vec<StarColumn<'_>> = match jointree {
            Some(tree) if !matches!(tree, JoinTree::Empty) => star_columns(tree, rtable),
            _ => rtable
                .iter()
                .flat_map(|rte| {
                    rte.columns
                        .iter()
                        .filter(|column| !column.hidden_from_star)
                        .map(|column| StarColumn {
                            rte_index: rte.rte_index,
                            column,
                        })
                })
                .collect(),
        };
        for star in ordered {
            let Some(rte) = rtable.iter().find(|rte| rte.rte_index == star.rte_index) else {
                continue;
            };
            entries.push(TargetEntry {
                resno: 0,
                name: star.column.name.clone(),
                expr: Expr::Var(Var {
                    varno: rte.rte_index,
                    relation: rte.alias.clone(),
                    varattno: star.column.attnum,
                    name: star.column.name.clone(),
                    var_type: star.column.type_oid,
                    varlevelsup: 0,
                }),
            });
        }
        return Ok(());
    }
    let selected: Vec<&RangeTblEntry> = match qualifier {
        None => rtable.iter().collect(),
        Some(name) => {
            let (schema, table, position) = match name.parts.len() {
                1 => (None, &name.parts[0], position(name.span)),
                2 => (
                    Some(&name.parts[0].value),
                    &name.parts[1],
                    position(name.span),
                ),
                _ => {
                    return Err(PlannerError::Syntax {
                        message: "improper qualified name (too many dotted names)".to_owned(),
                        position: position(name.span),
                    });
                }
            };
            let matching: Vec<&RangeTblEntry> = rtable
                .iter()
                .filter(|rte| {
                    rte.alias == table.value
                        && schema.is_none_or(|schema| rte.namespace_name == schema.as_str())
                })
                .collect();
            match matching.len() {
                0 => {
                    return Err(PlannerError::UndefinedTable {
                        name: object_display(name),
                        position,
                    });
                }
                1 => matching,
                _ => {
                    return Err(PlannerError::AmbiguousAlias {
                        name: object_display(name),
                        position,
                    });
                }
            }
        }
    };
    for rte in selected {
        for column in &rte.columns {
            // A qualified star includes columns hidden by an earlier USING
            // clause, but never the synthetic inheritance `tableoid` column.
            if column.hidden_from_star && column.name == "tableoid" {
                continue;
            }
            entries.push(TargetEntry {
                resno: 0,
                name: column.name.clone(),
                expr: Expr::Var(Var {
                    varno: rte.rte_index,
                    relation: rte.alias.clone(),
                    varattno: column.attnum,
                    name: column.name.clone(),
                    var_type: column.type_oid,
                    varlevelsup: 0,
                }),
            });
        }
    }
    Ok(())
}

fn output_name(expr: &Expr) -> String {
    expression_output_name(expr)
}

/// The default output column name, falling back to the SQL expression when
/// analysis rewrote it to a form whose expression name is not the written
/// name (a whole-row `t` becomes a composite, and `row_to_json(t)` becomes a
/// JSON object constructor).
fn output_name_for(analyzed: &Expr, raw: &SqlExpr) -> String {
    let derived = output_name(analyzed);
    let rewritten_json = matches!(
        analyzed,
        Expr::Func { name, .. }
            if name == "json_build_object" || name == "jsonb_build_object"
    ) && matches!(
        &raw.kind,
        ExprKind::Function(call)
            if matches!(
                function_basename(&call.name).as_str(),
                "row_to_json" | "to_json" | "to_jsonb"
            )
    );
    if derived == "?column?" || rewritten_json {
        if let Some(name) = sql_expr_output_name(raw) {
            return name;
        }
    }
    derived
}

/// The name PostgreSQL derives from a written SQL expression.
fn sql_expr_output_name(expr: &SqlExpr) -> Option<String> {
    match &expr.kind {
        ExprKind::ColumnRef(column_ref) => {
            column_ref.parts.last().map(|part| part.value.clone())
        }
        ExprKind::Function(call) => call.name.last().map(|part| part.value.clone()),
        ExprKind::Cast { expr, .. } | ExprKind::Collate { expr, .. } => {
            sql_expr_output_name(expr)
        }
        ExprKind::Nested(inner) => sql_expr_output_name(inner),
        _ => None,
    }
}

fn analyze_group_by(
    group_by: &[sql::GroupByItem],
    ctx: &Ctx<'_>,
    target_list: &[TargetEntry],
) -> Result<(Vec<Expr>, Vec<Vec<Expr>>), PlannerError> {
    let mut all_exprs: Vec<Expr> = Vec::new();
    let mut per_item: Vec<Vec<Vec<Expr>>> = Vec::with_capacity(group_by.len());
    let mut has_grouping_sets = false;
    for item in group_by {
        if !matches!(item.kind, sql::GroupByItemKind::Expr(_)) {
            has_grouping_sets = true;
        }
        per_item.push(expand_grouping_item(
            item,
            ctx,
            target_list,
            &mut all_exprs,
        )?);
    }
    if !has_grouping_sets {
        return Ok((all_exprs, Vec::new()));
    }
    let mut combined: Vec<Vec<Expr>> = vec![Vec::new()];
    for sets in per_item {
        let mut next: Vec<Vec<Expr>> = Vec::new();
        for prefix in &combined {
            for set in &sets {
                let mut merged = prefix.clone();
                for expr in set {
                    if !merged.contains(expr) {
                        merged.push(expr.clone());
                    }
                }
                if !next.contains(&merged) {
                    next.push(merged);
                }
            }
        }
        combined = next;
    }
    Ok((all_exprs, combined))
}

/// Expands one `GROUP BY` element into the list of grouping sets it denotes.
fn expand_grouping_item(
    item: &sql::GroupByItem,
    ctx: &Ctx<'_>,
    target_list: &[TargetEntry],
    all_exprs: &mut Vec<Expr>,
) -> Result<Vec<Vec<Expr>>, PlannerError> {
    match &item.kind {
        sql::GroupByItemKind::Expr(expr) => {
            let mut set = Vec::new();
            expand_grouping_expression(expr, ctx, target_list, all_exprs, &mut set)?;
            Ok(vec![set])
        }
        sql::GroupByItemKind::Empty => Ok(vec![Vec::new()]),
        sql::GroupByItemKind::GroupingSets(items) => {
            let mut sets = Vec::new();
            for child in items {
                sets.extend(expand_grouping_item(child, ctx, target_list, all_exprs)?);
            }
            if sets.is_empty() {
                sets.push(Vec::new());
            }
            Ok(sets)
        }
        sql::GroupByItemKind::Rollup(items) => {
            let exprs = analyze_group_item_list(items, ctx, target_list, all_exprs)?;
            Ok((0..=exprs.len())
                .rev()
                .map(|length| exprs[..length].to_vec())
                .collect())
        }
        sql::GroupByItemKind::Cube(items) => {
            let exprs = analyze_group_item_list(items, ctx, target_list, all_exprs)?;
            let count = exprs.len();
            let mut sets = Vec::with_capacity(1usize << count);
            for mask in 0..(1usize << count) {
                let set = exprs
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| mask & (1 << index) != 0)
                    .map(|(_, expr)| expr.clone())
                    .collect();
                sets.push(set);
            }
            Ok(sets)
        }
    }
}

fn analyze_group_item_list(
    items: &[sql::GroupByItem],
    ctx: &Ctx<'_>,
    target_list: &[TargetEntry],
    all_exprs: &mut Vec<Expr>,
) -> Result<Vec<Expr>, PlannerError> {
    let mut exprs = Vec::with_capacity(items.len());
    for item in items {
        match &item.kind {
            sql::GroupByItemKind::Expr(expr) => {
                expand_grouping_expression(expr, ctx, target_list, all_exprs, &mut exprs)?;
            }
            sql::GroupByItemKind::Empty => {}
            _ => {
                return Err(PlannerError::Unsupported {
                    feature: "nested GROUPING SETS/ROLLUP/CUBE inside ROLLUP or CUBE".to_owned(),
                    position: position(item.span),
                });
            }
        }
    }
    Ok(exprs)
}

/// Appends the expressions of one grouping element to `set`.
///
/// A row constructor `(a, b)` is a composite grouping element and contributes
/// both expressions, matching PostgreSQL's `ROLLUP ((a, b))` semantics.
fn expand_grouping_expression(
    expr: &SqlExpr,
    ctx: &Ctx<'_>,
    target_list: &[TargetEntry],
    all_exprs: &mut Vec<Expr>,
    set: &mut Vec<Expr>,
) -> Result<(), PlannerError> {
    if let ExprKind::Row(items) = &expr.kind {
        for item in items {
            expand_grouping_expression(item, ctx, target_list, all_exprs, set)?;
        }
        return Ok(());
    }
    let analyzed = analyze_group_expression(expr, ctx, target_list)?;
    if !all_exprs.contains(&analyzed) {
        all_exprs.push(analyzed.clone());
    }
    if !set.contains(&analyzed) {
        set.push(analyzed);
    }
    Ok(())
}

/// Resolves one `DISTINCT ON` expression.
///
/// Like `GROUP BY`, `DISTINCT ON` accepts ordinals and output names, and an
/// input column wins over an output alias of the same name.
fn analyze_distinct_on_expression(
    item: &SqlExpr,
    ctx: &Ctx<'_>,
    target_list: &[TargetEntry],
) -> Result<Expr, PlannerError> {
    match ordinal_of(item) {
        Ordinal::Position(index) => {
            let valid = usize::try_from(index)
                .ok()
                .filter(|index| *index >= 1 && *index <= target_list.len());
            let Some(index) = valid else {
                return Err(PlannerError::InvalidColumnReference {
                    message: format!("DISTINCT ON position {index} is not in select list"),
                    position: position(item.span),
                });
            };
            Ok(target_list[index - 1].expr.clone())
        }
        Ordinal::NonInteger => Err(PlannerError::Syntax {
            message: "non-integer constant in DISTINCT ON".to_owned(),
            position: position(item.span),
        }),
        Ordinal::Other => match analyze_expr(item, ctx, true) {
            Ok(expr) => Ok(expr),
            Err(error @ PlannerError::UndefinedColumn { .. }) => {
                match output_alias(item, target_list) {
                    AliasResolution::Found(expr) => Ok(expr),
                    AliasResolution::Ambiguous => Err(ambiguous_output_name("DISTINCT ON", item)),
                    AliasResolution::NotFound => Err(error),
                }
            }
            Err(other) => Err(other),
        },
    }
}

fn analyze_group_expression(
    item: &SqlExpr,
    ctx: &Ctx<'_>,
    target_list: &[TargetEntry],
) -> Result<Expr, PlannerError> {
    let analyzed = match ordinal_of(item) {
        Ordinal::Position(index) => {
            let valid = usize::try_from(index)
                .ok()
                .filter(|index| *index >= 1 && *index <= target_list.len());
            let Some(index) = valid else {
                return Err(PlannerError::InvalidColumnReference {
                    message: format!("GROUP BY position {index} is not in select list"),
                    position: position(item.span),
                });
            };
            target_list[index - 1].expr.clone()
        }
        Ordinal::NonInteger => {
            return Err(PlannerError::Syntax {
                message: "non-integer constant in GROUP BY".to_owned(),
                position: position(item.span),
            });
        }
        Ordinal::Other => match analyze_expr(item, ctx, false) {
            Ok(analyzed) => analyzed,
            Err(error @ PlannerError::UndefinedColumn { .. }) => {
                match output_alias(item, target_list) {
                    AliasResolution::Found(expr) => expr,
                    AliasResolution::Ambiguous => {
                        return Err(ambiguous_output_name("GROUP BY", item));
                    }
                    AliasResolution::NotFound => return Err(error),
                }
            }
            Err(other) => return Err(other),
        },
    };
    if analyzed.contains_aggregate() {
        return Err(PlannerError::Grouping {
            message: "aggregate functions are not allowed in GROUP BY".to_owned(),
            position: position(item.span),
        });
    }
    Ok(analyzed)
}

/// How a bare name in `ORDER BY` / `GROUP BY` resolves against the output
/// target list.
enum AliasResolution {
    /// No target entry has that name.
    NotFound,
    /// Exactly one target entry has that name.
    Found(Expr),
    /// Several target entries share that name.
    Ambiguous,
}

fn output_alias(expr: &SqlExpr, target_list: &[TargetEntry]) -> AliasResolution {
    let ExprKind::ColumnRef(column_ref) = &expr.kind else {
        return AliasResolution::NotFound;
    };
    if column_ref.parts.len() != 1 {
        return AliasResolution::NotFound;
    }
    let name = &column_ref.parts[0].value;
    let mut matching = target_list.iter().filter(|entry| entry.name == *name);
    match (matching.next(), matching.next()) {
        (None, _) => AliasResolution::NotFound,
        (Some(entry), None) => AliasResolution::Found(entry.expr.clone()),
        (Some(_), Some(_)) => AliasResolution::Ambiguous,
    }
}

fn ambiguous_output_name(clause: &str, expr: &SqlExpr) -> PlannerError {
    let name = match &expr.kind {
        ExprKind::ColumnRef(column_ref) => column_ref
            .parts
            .first()
            .map_or("?column?", |part| part.value.as_str()),
        _ => "?column?",
    };
    PlannerError::Message {
        sqlstate: SqlState::AmbiguousColumn,
        message: format!("{clause} \"{name}\" is ambiguous"),
        position: position(expr.span),
    }
}

/// A numeric constant in `ORDER BY` / `GROUP BY`, which PostgreSQL treats as
/// a 1-based output-column ordinal.
enum Ordinal {
    /// An integer constant (possibly negated).
    Position(i64),
    /// A numeric constant that is not an integer, which PostgreSQL rejects.
    NonInteger,
    /// Not a numeric constant.
    Other,
}

fn ordinal_of(expr: &SqlExpr) -> Ordinal {
    match &expr.kind {
        ExprKind::Literal(sql::Literal::Number(number)) => number
            .parse::<i64>()
            .map_or(Ordinal::NonInteger, Ordinal::Position),
        ExprKind::Unary { op, expr: inner } => {
            if let ExprKind::Literal(sql::Literal::Number(number)) = &inner.kind {
                match number.parse::<i64>() {
                    Ok(value) => match op {
                        sql::UnaryOp::Minus => Ordinal::Position(-value),
                        sql::UnaryOp::Plus => Ordinal::Position(value),
                        sql::UnaryOp::Not | sql::UnaryOp::Other(_) => Ordinal::Other,
                    },
                    Err(_) => Ordinal::NonInteger,
                }
            } else {
                Ordinal::Other
            }
        }
        _ => Ordinal::Other,
    }
}

fn validate_grouping(
    target_list: &[TargetEntry],
    having: &Option<Expr>,
    group_by: &[Expr],
    rtable: &[RangeTblEntry],
) -> Result<(), PlannerError> {
    let has_aggregate = target_list
        .iter()
        .any(|entry| entry.expr.contains_aggregate())
        || having.as_ref().is_some_and(Expr::contains_aggregate);
    let has_grouping = !group_by.is_empty() || has_aggregate || having.is_some();
    if !has_grouping {
        return Ok(());
    }
    let mut used = Vec::new();
    for entry in target_list {
        entry.expr.collect_non_aggregate_vars(&mut used);
    }
    if let Some(having) = having {
        having.collect_non_aggregate_vars(&mut used);
    }
    check_grouped_columns(&used, group_by, rtable)
}

/// Validates that `ORDER BY` expressions of a grouped query only use grouped
/// columns or aggregates, like PostgreSQL's `parseCheckAggregates`.
fn validate_sort_grouping(
    sort_clause: &[SortGroupClause],
    group_by: &[Expr],
    rtable: &[RangeTblEntry],
) -> Result<(), PlannerError> {
    let mut used = Vec::new();
    for clause in sort_clause {
        clause.expr.collect_non_aggregate_vars(&mut used);
    }
    check_grouped_columns(&used, group_by, rtable)
}

fn check_grouped_columns(
    used: &[Var],
    group_by: &[Expr],
    rtable: &[RangeTblEntry],
) -> Result<(), PlannerError> {
    let mut grouped: HashSet<(usize, i16)> = HashSet::new();
    for expr in group_by {
        let mut vars = Vec::new();
        expr.collect_vars(&mut vars);
        grouped.extend(vars.into_iter().map(|var| (var.varno, var.varattno)));
    }
    for var in used {
        if !grouped.contains(&(var.varno, var.varattno)) {
            let alias = rtable
                .iter()
                .find(|rte| rte.rte_index == var.varno)
                .map_or("?", |rte| rte.alias.as_str());
            return Err(PlannerError::Grouping {
                message: format!(
                    "column \"{alias}.{}\" must appear in the GROUP BY clause or be used in an aggregate function",
                    var.name
                ),
                position: None,
            });
        }
    }
    Ok(())
}

fn analyze_order_by(
    items: &[sql::OrderByItem],
    ctx: &Ctx<'_>,
    target_list: &[TargetEntry],
    resolve_output_names: bool,
) -> Result<Vec<SortGroupClause>, PlannerError> {
    let mut result = Vec::with_capacity(items.len());
    for item in items {
        let expr = match ordinal_of(&item.expr) {
            Ordinal::Position(index) if resolve_output_names => {
                let valid = usize::try_from(index)
                    .ok()
                    .filter(|index| *index >= 1 && *index <= target_list.len());
                let Some(index) = valid else {
                    return Err(PlannerError::InvalidColumnReference {
                        message: format!("ORDER BY position {index} is not in select list"),
                        position: position(item.span),
                    });
                };
                target_list[index - 1].expr.clone()
            }
            Ordinal::NonInteger if resolve_output_names => {
                return Err(PlannerError::Syntax {
                    message: "non-integer constant in ORDER BY".to_owned(),
                    position: position(item.span),
                });
            }
            _ => match output_alias(&item.expr, target_list) {
                AliasResolution::Found(expr) => expr,
                AliasResolution::Ambiguous => {
                    return Err(ambiguous_output_name("ORDER BY", &item.expr));
                }
                AliasResolution::NotFound => analyze_expr(&item.expr, ctx, true)?,
            },
        };
        let ascending = !matches!(item.order, Some(sql::SortOrder::Desc));
        let nulls_first = match item.nulls {
            Some(sql::NullsOrder::First) => true,
            Some(sql::NullsOrder::Last) => false,
            None => !ascending,
        };
        result.push(SortGroupClause {
            expr,
            ascending,
            nulls_first,
        });
    }
    Ok(result)
}

fn analyze_limit(expr: &SqlExpr) -> Result<i64, PlannerError> {
    match &expr.kind {
        ExprKind::Literal(sql::Literal::Number(number)) => {
            let value = number.parse::<i64>().map_err(|_| PlannerError::Syntax {
                message: format!("invalid LIMIT/OFFSET value: {number}"),
                position: position(expr.span),
            })?;
            if value < 0 {
                return Err(PlannerError::Syntax {
                    message: "LIMIT/OFFSET must not be negative".to_owned(),
                    position: position(expr.span),
                });
            }
            Ok(value)
        }
        _ => Err(PlannerError::Unsupported {
            feature: "non-constant LIMIT/OFFSET".to_owned(),
            position: position(expr.span),
        }),
    }
}

// ---------------------------------------------------------------------------
// INSERT / UPDATE / DELETE
// ---------------------------------------------------------------------------

fn analyze_create_schema(
    _catalog: &Catalog,
    stmt: &sql::CreateSchemaStmt,
) -> Result<CreateSchemaQuery, PlannerError> {
    if !stmt.elements.is_empty() {
        return Err(PlannerError::Unsupported {
            feature: "CREATE SCHEMA with schema elements".to_owned(),
            position: position(stmt.span),
        });
    }
    let name = match (&stmt.name, &stmt.authorization) {
        (Some(name), _) => name.value.clone(),
        (None, Some(auth)) => auth.value.clone(),
        (None, None) => {
            return Err(PlannerError::Syntax {
                message: "CREATE SCHEMA requires a schema name or AUTHORIZATION".to_owned(),
                position: position(stmt.span),
            });
        }
    };
    if name.is_empty() {
        return Err(PlannerError::Syntax {
            message: "CREATE SCHEMA requires a schema name".to_owned(),
            position: position(stmt.span),
        });
    }
    Ok(CreateSchemaQuery {
        name,
        if_not_exists: stmt.if_not_exists,
        authorization: stmt.authorization.as_ref().map(|ident| ident.value.clone()),
    })
}

fn analyze_create_view(
    catalog: &Catalog,
    stmt: &sql::CreateViewStmt,
) -> Result<CreateViewQuery, PlannerError> {
    if stmt.check_option.is_some() {
        return Err(PlannerError::Unsupported {
            feature: "CREATE VIEW ... WITH CHECK OPTION".to_owned(),
            position: position(stmt.span),
        });
    }
    let (namespace, namespace_name) = creation_namespace(catalog, &stmt.name)?;
    let name = stmt
        .name
        .last()
        .map(|ident| ident.value.clone())
        .unwrap_or_default();
    let mut query = analyze_select(catalog, &stmt.query)?;
    resolve_unknown_outputs(&mut query);
    let columns = stmt
        .columns
        .iter()
        .map(|column| column.value.clone())
        .collect::<Vec<_>>();
    if !columns.is_empty() && columns.len() != query.target_list.len() {
        return Err(PlannerError::InvalidColumnReference {
            message: format!(
                "CREATE VIEW specifies {} column name(s), but query has {} column(s)",
                columns.len(),
                query.target_list.len()
            ),
            position: position(stmt.span),
        });
    }
    Ok(CreateViewQuery {
        name,
        namespace,
        namespace_name,
        or_replace: stmt.or_replace,
        temporary: stmt.temporary,
        columns,
        query: Box::new(query),
    })
}

fn analyze_create_index(
    catalog: &Catalog,
    stmt: &sql::CreateIndexStmt,
) -> Result<CreateIndexQuery, PlannerError> {
    if stmt.only {
        return Err(PlannerError::Unsupported {
            feature: "CREATE INDEX ... ONLY".to_owned(),
            position: position(stmt.span),
        });
    }
    if !stmt.include.is_empty() {
        return Err(PlannerError::Unsupported {
            feature: "CREATE INDEX ... INCLUDE".to_owned(),
            position: position(stmt.span),
        });
    }
    if !stmt.storage_parameters.is_empty() || stmt.tablespace.is_some() || stmt.nulls_not_distinct {
        return Err(PlannerError::Unsupported {
            feature: "CREATE INDEX storage parameters/tablespace/NULLS NOT DISTINCT".to_owned(),
            position: position(stmt.span),
        });
    }
    let relation = resolve_relation(catalog, &stmt.table)?;
    let rte = base_rte(catalog, relation, 1)?;
    let mut columns = Vec::with_capacity(stmt.columns.len());
    for (idx, column) in stmt.columns.iter().enumerate() {
        if column.collate.is_some()
            || column.opclass.is_some()
            || !column.opclass_options.is_empty()
        {
            return Err(PlannerError::Unsupported {
                feature: "CREATE INDEX collation/operator class options".to_owned(),
                position: position(column.span),
            });
        }
        let expr = analyze_expr(
            &column.expr,
            &Ctx::new(catalog, std::slice::from_ref(&rte), &[]).in_clause(Clause::IndexExpression),
            false,
        )?;
        let name = match &column.expr.kind {
            ExprKind::ColumnRef(ColumnRef { parts, .. }) => parts
                .last()
                .map(|part| part.value.clone())
                .unwrap_or_else(|| format!("expr{}", idx + 1)),
            _ => format!("expr{}", idx + 1),
        };
        let descending = matches!(column.order, Some(sql::SortOrder::Desc));
        let nulls_first = match column.nulls {
            Some(sql::NullsOrder::First) => true,
            Some(sql::NullsOrder::Last) => false,
            None => descending,
        };
        columns.push(CreateIndexColumn {
            expr,
            name,
            descending,
            nulls_first,
        });
    }
    let predicate = match &stmt.where_clause {
        Some(expr) => {
            let span = expr.span;
            let analyzed = analyze_expr(
                expr,
                &Ctx::new(catalog, std::slice::from_ref(&rte), &[]).in_clause(Clause::Where),
                false,
            )?;
            Some(coerce_to(analyzed, OID_BOOL, position(span))?)
        }
        None => None,
    };
    let name = stmt
        .name
        .as_ref()
        .and_then(|name| name.last())
        .map(|ident| ident.value.clone())
        .unwrap_or_else(|| {
            let col = columns
                .first()
                .map(|column| column.name.as_str())
                .unwrap_or("expr");
            format!("{}_{}_idx", rte.relation_name, col)
        });
    Ok(CreateIndexQuery {
        name,
        relation: rte,
        unique: stmt.unique,
        concurrent: stmt.concurrently,
        if_not_exists: stmt.if_not_exists,
        access_method: stmt
            .method
            .as_ref()
            .map(|method| method.value.clone())
            .unwrap_or_else(|| "btree".to_owned()),
        columns,
        predicate,
    })
}

fn analyze_create_sequence(
    catalog: &Catalog,
    stmt: &sql::CreateSequenceStmt,
) -> Result<CreateSequenceQuery, PlannerError> {
    if stmt.temporary {
        return Err(PlannerError::Unsupported {
            feature: "temporary sequences".to_owned(),
            position: position(stmt.span),
        });
    }
    if !stmt.options.is_empty() {
        return Err(PlannerError::Unsupported {
            feature: "CREATE SEQUENCE options".to_owned(),
            position: position(stmt.options[0].span),
        });
    }
    let (namespace, namespace_name) = creation_namespace(catalog, &stmt.name)?;
    let name = stmt
        .name
        .last()
        .map(|ident| ident.value.clone())
        .unwrap_or_default();
    if name.is_empty() {
        return Err(PlannerError::Syntax {
            message: "CREATE SEQUENCE requires a sequence name".to_owned(),
            position: position(stmt.span),
        });
    }
    Ok(CreateSequenceQuery {
        name,
        namespace,
        namespace_name,
        if_not_exists: stmt.if_not_exists,
        temporary: stmt.temporary,
    })
}

fn analyze_create_type(
    catalog: &Catalog,
    stmt: &sql::CreateTypeStmt,
) -> Result<CreateTypeQuery, PlannerError> {
    if !stmt.attributes.is_empty() || !stmt.options.is_empty() || stmt.labels.is_empty() {
        return Err(PlannerError::Unsupported {
            feature: "CREATE TYPE forms other than AS ENUM".to_owned(),
            position: position(stmt.span),
        });
    }
    let (namespace, namespace_name) = creation_namespace(catalog, &stmt.name)?;
    let name = stmt
        .name
        .last()
        .map(|ident| ident.value.clone())
        .unwrap_or_default();
    if name.is_empty() {
        return Err(PlannerError::Syntax {
            message: "CREATE TYPE requires a type name".to_owned(),
            position: position(stmt.span),
        });
    }
    Ok(CreateTypeQuery {
        name,
        namespace,
        namespace_name,
        labels: stmt.labels.clone(),
    })
}

fn analyze_create_domain(
    catalog: &Catalog,
    stmt: &sql::CreateDomainStmt,
) -> Result<CreateDomainQuery, PlannerError> {
    if stmt.collate.is_some() {
        return Err(PlannerError::Unsupported {
            feature: "CREATE DOMAIN COLLATE".to_owned(),
            position: position(stmt.span),
        });
    }
    if stmt.default.is_some() {
        return Err(PlannerError::Unsupported {
            feature: "CREATE DOMAIN DEFAULT".to_owned(),
            position: position(stmt.span),
        });
    }
    if !stmt.constraints.is_empty() {
        return Err(PlannerError::Unsupported {
            feature: "CREATE DOMAIN constraints".to_owned(),
            position: position(stmt.constraints[0].span),
        });
    }
    let (namespace, namespace_name) = creation_namespace(catalog, &stmt.name)?;
    let name = stmt
        .name
        .last()
        .map(|ident| ident.value.clone())
        .unwrap_or_default();
    if name.is_empty() {
        return Err(PlannerError::Syntax {
            message: "CREATE DOMAIN requires a domain name".to_owned(),
            position: position(stmt.span),
        });
    }
    let base_type_oid = resolve_type_name(catalog, &stmt.type_name)?;
    Ok(CreateDomainQuery {
        name,
        namespace,
        namespace_name,
        base_type_oid,
    })
}

fn drop_object_name(object_type: sql::DropObjectType) -> &'static str {
    match object_type {
        sql::DropObjectType::Table => "TABLE",
        sql::DropObjectType::Index => "INDEX",
        sql::DropObjectType::View => "VIEW",
        sql::DropObjectType::MaterializedView => "MATERIALIZED VIEW",
        sql::DropObjectType::Sequence => "SEQUENCE",
        sql::DropObjectType::Schema => "SCHEMA",
        sql::DropObjectType::Database => "DATABASE",
        sql::DropObjectType::Type => "TYPE",
        sql::DropObjectType::Function => "FUNCTION",
        sql::DropObjectType::Publication => "PUBLICATION",
        sql::DropObjectType::Subscription => "SUBSCRIPTION",
        sql::DropObjectType::Aggregate => "AGGREGATE",
        sql::DropObjectType::Statistics => "STATISTICS",
        _ => "object",
    }
}

fn analyze_drop(catalog: &Catalog, stmt: &sql::DropStmt) -> Result<DropObjectQuery, PlannerError> {
    let kind = match stmt.object_type {
        sql::DropObjectType::Table => DropObjectKind::Table,
        sql::DropObjectType::View => DropObjectKind::View,
        sql::DropObjectType::Index => DropObjectKind::Index,
        sql::DropObjectType::Schema => DropObjectKind::Schema,
        sql::DropObjectType::Sequence => DropObjectKind::Sequence,
        sql::DropObjectType::Type => DropObjectKind::Type,
        sql::DropObjectType::Domain => DropObjectKind::Domain,
        _ => {
            return Err(PlannerError::Unsupported {
                feature: format!("DROP {} statements", drop_object_name(stmt.object_type)),
                position: position(stmt.span),
            });
        }
    };
    if stmt.concurrently {
        return Err(PlannerError::Unsupported {
            feature: "DROP ... CONCURRENTLY".to_owned(),
            position: position(stmt.span),
        });
    }
    let mut names = Vec::with_capacity(stmt.names.len());
    for name in &stmt.names {
        match kind {
            DropObjectKind::Schema => {
                if name.parts.len() != 1 {
                    return Err(PlannerError::Syntax {
                        message: "improper qualified name (too many dotted names)".to_owned(),
                        position: position(name.span),
                    });
                }
                let schema_name = lookup_name(&name.parts[0]);
                match catalog.namespace(&schema_name) {
                    Ok(ns) => names.push(DropTarget {
                        name: ns.name.clone(),
                        namespace_name: None,
                        oid: Some(ns.oid),
                    }),
                    Err(_) if stmt.if_exists => names.push(DropTarget {
                        name: object_display(name),
                        namespace_name: None,
                        oid: None,
                    }),
                    Err(_) => {
                        return Err(PlannerError::UndefinedObject {
                            name: format!("schema \"{}\"", object_display(name)),
                            position: position(name.span),
                        });
                    }
                }
            }
            DropObjectKind::Type | DropObjectKind::Domain => {
                // Types/domains are not relation entries; resolve name shape and
                // schema qualification minimally. Missing-object resolution is
                // deferred to execution/catalog type lookup.
                let (namespace_name, local_name) = match name.parts.len() {
                    1 => (None, lookup_name(&name.parts[0]).into_owned()),
                    2 => {
                        let ns = catalog
                            .namespace(&lookup_name(&name.parts[0]))
                            .map_err(|error| catalog_error(error, position(name.parts[0].span)))?;
                        (
                            Some(ns.name.clone()),
                            lookup_name(&name.parts[1]).into_owned(),
                        )
                    }
                    _ => {
                        return Err(PlannerError::Syntax {
                            message: "improper qualified name (too many dotted names)".to_owned(),
                            position: position(name.span),
                        });
                    }
                };
                names.push(DropTarget {
                    name: local_name,
                    namespace_name,
                    oid: None,
                });
            }
            _ => match resolve_relation(catalog, name) {
                Ok(rel) => {
                    let ok = matches!(
                        (kind, rel.relkind),
                        (DropObjectKind::Table, RelKind::Table | RelKind::PartitionedTable | RelKind::ForeignTable)
                            | (DropObjectKind::View, RelKind::View | RelKind::MaterializedView)
                            | (DropObjectKind::Index, RelKind::Index | RelKind::PartitionedIndex)
                            | (DropObjectKind::Sequence, RelKind::Sequence)
                    );
                    if !ok {
                        return Err(PlannerError::Message {
                            sqlstate: SqlState::WrongObjectType,
                            message: format!("\"{}\" is not a {}", object_display(name), kind.as_str().to_lowercase()),
                            position: position(name.span),
                        });
                    }
                    let ns = catalog
                        .namespace_by_oid(rel.namespace)
                        .map_err(|e| catalog_error(e, position(name.span)))?;
                    names.push(DropTarget {
                        name: rel.name.clone(),
                        namespace_name: Some(ns.name.clone()),
                        oid: Some(rel.oid),
                    });
                }
                Err(PlannerError::UndefinedTable { .. }) if stmt.if_exists => {
                    names.push(DropTarget {
                        name: object_display(name),
                        namespace_name: None,
                        oid: None,
                    });
                }
                Err(e) => return Err(e),
            },
        }
    }
    Ok(DropObjectQuery {
        kind,
        if_exists: stmt.if_exists,
        names,
        cascade: stmt.cascade,
    })
}

fn analyze_truncate(
    catalog: &Catalog,
    stmt: &sql::TruncateStmt,
) -> Result<TruncateQuery, PlannerError> {
    if stmt.only {
        return Err(PlannerError::Unsupported {
            feature: "TRUNCATE ONLY".to_owned(),
            position: position(stmt.span),
        });
    }
    let mut targets = Vec::with_capacity(stmt.tables.len());
    for (index, name) in stmt.tables.iter().enumerate() {
        let relation = resolve_relation(catalog, name)?;
        match relation.relkind {
            RelKind::Table | RelKind::PartitionedTable => {}
            _ => {
                return Err(PlannerError::Message {
                    sqlstate: SqlState::WrongObjectType,
                    message: format!("\"{}\" is not a table", object_display(name)),
                    position: position(name.span),
                });
            }
        }
        let rte = base_rte(catalog, relation, index + 1)?;
        targets.push(TruncateTarget { relation: rte });
    }
    Ok(TruncateQuery {
        targets,
        cascade: stmt.cascade,
        restart_identity: stmt.restart_identity,
    })
}

fn resolve_target_column(
    relation: &RangeTblEntry,
    target: &[SqlIdent],
) -> Result<ResolvedColumn, PlannerError> {
    let name = &target[0];
    let column = relation.column(&name.value).cloned().ok_or_else(|| {
        PlannerError::UndefinedColumnOfRelation {
            name: name.value.clone(),
            relation: relation.relation_name.clone(),
            position: position(name.span),
        }
    })?;
    if let Some(field) = target.get(1) {
        // PostgreSQL reads everything after the first name as assignment
        // indirection; a plain (non-composite) column has no fields.
        return Err(PlannerError::TypeMismatch {
            message: format!(
                "cannot assign to field \"{}\" of column \"{}\" because its type {} is not a composite type",
                field.value,
                column.name,
                type_name(column.type_oid)
            ),
            position: position(field.span),
        });
    }
    Ok(column)
}

/// Analyzes `CREATE TABLE`.
///
/// The access method from `USING` is recorded (default `heap`). Storage
/// parameters and a tablespace are accepted but ignored: the catalog's
/// [`rusty_catalog::RelationOptions`] keeps its default tablespace and no
/// per-relation storage parameters. `PARTITION BY` is rejected.
fn analyze_create_table(
    catalog: &Catalog,
    stmt: &sql::CreateTableStmt,
) -> Result<CreateTableQuery, PlannerError> {
    let (namespace, namespace_name) = creation_namespace(catalog, &stmt.name)?;
    let relation_name = stmt
        .name
        .last()
        .map(|ident| ident.value.clone())
        .unwrap_or_default();
    let mut columns = Vec::with_capacity(stmt.columns.len());
    for column in &stmt.columns {
        let type_oid = resolve_type_name(catalog, &column.type_name)?;
        let not_null = column.constraints.iter().any(|constraint| {
            matches!(
                constraint.kind,
                sql::ColumnConstraintKind::NotNull | sql::ColumnConstraintKind::PrimaryKey
            )
        });
        columns.push(CreateColumn {
            name: column.name.value.clone(),
            type_oid,
            not_null,
        });
    }
    Ok(CreateTableQuery {
        relation_name,
        namespace,
        namespace_name,
        if_not_exists: stmt.if_not_exists,
        temporary: stmt.temporary,
        columns,
        access_method: stmt
            .using
            .as_ref()
            .map_or_else(|| "heap".to_owned(), |method| method.value.clone()),
        ignored_storage_parameters: stmt
            .storage_parameters
            .iter()
            .map(|parameter| parameter.name.value.clone())
            .collect(),
        ignored_tablespace: stmt.tablespace.as_ref().map(object_display),
    })
}

/// Resolves the namespace a `CREATE` should place its object in.
///
/// A qualified name must name an existing schema. An unqualified name uses the
/// first existing schema on `search_path`, skipping `pg_catalog` (which is
/// searched implicitly but is not a creation target), and falls back to
/// `public`.
fn creation_namespace(catalog: &Catalog, name: &ObjectName) -> Result<(Oid, String), PlannerError> {
    match name.parts.len() {
        1 => {
            for entry in catalog.search_path() {
                if entry == "pg_catalog" {
                    continue;
                }
                if let Ok(namespace) = catalog.namespace(entry) {
                    return Ok((namespace.oid, namespace.name.clone()));
                }
            }
            let namespace = catalog
                .namespace("public")
                .map_err(|error| catalog_error(error, position(name.span)))?;
            Ok((namespace.oid, namespace.name.clone()))
        }
        2 => {
            let namespace = catalog
                .namespace(&lookup_name(&name.parts[0]))
                .map_err(|error| catalog_error(error, position(name.parts[0].span)))?;
            Ok((namespace.oid, namespace.name.clone()))
        }
        _ => Err(PlannerError::Syntax {
            message: "improper qualified name (too many dotted names)".to_owned(),
            position: position(name.span),
        }),
    }
}

fn analyze_merge(catalog: &Catalog, stmt: &sql::MergeStmt) -> Result<MergeQuery, PlannerError> {
    let local_ctes = analyze_with_clause(catalog, stmt.with.as_ref(), &[], &[])?;
    let relation = resolve_relation(catalog, &stmt.target)?;
    let mut target = base_rte(catalog, relation, 1)?;
    if let Some(alias) = &stmt.target_alias {
        target.alias = alias.value.clone();
    }
    let target_column = target.clone();
    let mut rtable = vec![target];
    let source_tree = analyze_from_relation(catalog, &stmt.source, &mut rtable, &[], &local_ctes)?;
    let mut ctx = Ctx::new(catalog, &rtable, &[]);
    ctx.ctes = local_ctes.clone();
    let on_ctx = ctx.in_clause_no_windows(Clause::JoinOn);
    let on = analyze_expr(&stmt.on, &on_ctx, false)?;
    let on = analyze_boolean(on, stmt.on.span, "MERGE/ON")?;
    let jointree = JoinTree::Join(Box::new(JoinNode {
        join_type: JoinType::Right,
        left: JoinTree::RangeTblRef(1),
        right: source_tree,
        quals: vec![on.clone()],
        using_columns: Vec::new(),
    }));

    let mut whens = Vec::with_capacity(stmt.whens.len());
    let mut matched_unconditional = false;
    let mut not_matched_unconditional = false;
    for when in &stmt.whens {
        if (when.matched && matched_unconditional) || (!when.matched && not_matched_unconditional) {
            return Err(PlannerError::Syntax {
                message: "unreachable WHEN clause specified after unconditional WHEN clause"
                    .to_owned(),
                position: position(when.span),
            });
        }
        match (&when.action, when.matched) {
            (sql::MergeAction::Insert { .. }, true) => {
                return Err(PlannerError::Syntax {
                    message: "syntax error at or near \"INSERT\"".to_owned(),
                    position: position(when.span),
                });
            }
            (sql::MergeAction::Update { .. }, false) => {
                return Err(PlannerError::Syntax {
                    message: "syntax error at or near \"UPDATE\"".to_owned(),
                    position: position(when.span),
                });
            }
            (sql::MergeAction::Delete, false) => {
                return Err(PlannerError::Syntax {
                    message: "syntax error at or near \"DELETE\"".to_owned(),
                    position: position(when.span),
                });
            }
            _ => {}
        }
        let condition = match &when.condition {
            Some(condition) => {
                let when_ctx = ctx.in_clause_no_windows(Clause::MergeWhen);
                let analyzed = analyze_expr(condition, &when_ctx, false)?;
                Some(analyze_boolean(analyzed, condition.span, "MERGE/WHEN")?)
            }
            None => None,
        };
        if when.condition.is_none() {
            if when.matched {
                matched_unconditional = true;
            } else {
                not_matched_unconditional = true;
            }
        }
        let action = match &when.action {
            sql::MergeAction::Update { assignments } => {
                let update_ctx = ctx.in_clause_no_windows(Clause::Update);
                let mut resolved = Vec::with_capacity(assignments.len());
                for assignment in assignments {
                    let column = resolve_target_column(&target_column, &assignment.target)?;
                    if resolved
                        .iter()
                        .any(|existing: &Assignment| existing.column.attnum == column.attnum)
                    {
                        return Err(PlannerError::Syntax {
                            message: format!(
                                "multiple assignments to same column \"{}\"",
                                column.name
                            ),
                            position: position(assignment.target[0].span),
                        });
                    }
                    let value = analyze_expr(&assignment.value, &update_ctx, false)?;
                    let value = coerce_to_target_column(
                        catalog,
                        target_column.relation_oid,
                        &column,
                        value,
                        position(assignment.value.span),
                    )?;
                    resolved.push(Assignment { column, value });
                }
                MergeActionPlan::Update(resolved)
            }
            sql::MergeAction::Delete => MergeActionPlan::Delete,
            sql::MergeAction::DoNothing => MergeActionPlan::DoNothing,
            sql::MergeAction::Insert {
                columns, values, ..
            } => {
                let values_ctx = ctx.in_clause_no_windows(Clause::Values);
                let target_columns: Vec<ResolvedColumn> = if columns.is_empty() {
                    target_column.columns.clone()
                } else {
                    columns
                        .iter()
                        .map(|ident| {
                            target_column.column(&ident.value).cloned().ok_or_else(|| {
                                PlannerError::UndefinedColumn {
                                    name: ident.value.clone(),
                                    position: position(ident.span),
                                }
                            })
                        })
                        .collect::<Result<_, _>>()?
                };
                if values.len() != target_columns.len() {
                    return Err(PlannerError::Syntax {
                        message: "MERGE INSERT has a different number of values than columns"
                            .to_owned(),
                        position: position(when.span),
                    });
                }
                let mut analyzed_values = Vec::with_capacity(values.len());
                for (value, column) in values.iter().zip(&target_columns) {
                    let analyzed = analyze_expr(value, &values_ctx, false)?;
                    let analyzed = coerce_to_target_column(
                        catalog,
                        target_column.relation_oid,
                        column,
                        analyzed,
                        position(value.span),
                    )?;
                    analyzed_values.push(analyzed);
                }
                MergeActionPlan::Insert {
                    columns: target_columns,
                    values: analyzed_values,
                }
            }
        };
        whens.push(MergeWhenPlan {
            matched: when.matched,
            condition,
            action,
        });
    }

    let returning_ctx = ctx.in_clause_no_windows(Clause::Returning);
    let returning = analyze_target_list(&stmt.returning, &returning_ctx, None, false)?;

    let mut query = MergeQuery {
        target: rtable[0].clone(),
        rtable,
        jointree,
        on,
        whens,
        returning,
        ctes: local_ctes,
    };
    let mut counts = std::collections::BTreeMap::new();
    count_cte_references_in_rtable(&query.rtable, &mut counts);
    count_cte_references_in_merge(&query, &mut counts);
    finalize_ctes_list(&mut query.ctes, &counts);
    let ctes = query.ctes.clone();
    apply_cte_materialization(&mut query.rtable, &ctes);
    Ok(query)
}

fn analyze_insert(catalog: &Catalog, stmt: &sql::InsertStmt) -> Result<InsertQuery, PlannerError> {
    let local_ctes = analyze_with_clause(catalog, stmt.with.as_ref(), &[], &[])?;
    let relation = resolve_relation(catalog, &stmt.table)?;
    let rte = base_rte(catalog, relation, 1)?;

    let mut columns: Vec<ResolvedColumn> = Vec::new();
    if stmt.columns.is_empty() {
        columns.extend(rte.columns.iter().cloned());
    } else {
        for ident in &stmt.columns {
            let column = rte.column(&ident.value).cloned().ok_or_else(|| {
                PlannerError::UndefinedColumnOfRelation {
                    name: ident.value.clone(),
                    relation: rte.relation_name.clone(),
                    position: position(ident.span),
                }
            })?;
            if columns
                .iter()
                .any(|existing| existing.attnum == column.attnum)
            {
                return Err(PlannerError::DuplicateColumn {
                    name: ident.value.clone(),
                    position: position(ident.span),
                });
            }
            columns.push(column);
        }
    }
    let has_column_list = !stmt.columns.is_empty();

    let source = match &stmt.source {
        SqlInsertSource::Values(rows) => {
            if rows.len() > 1 {
                let expected = rows[0].len();
                for row in &rows[1..] {
                    if row.len() != expected {
                        return Err(PlannerError::Syntax {
                            message: "VALUES lists must all be the same length".to_owned(),
                            position: row.first().and_then(|expr| position(expr.span)),
                        });
                    }
                }
            }
            let mut analyzed_rows = Vec::with_capacity(rows.len());
            for row in rows {
                if row.len() > columns.len() {
                    return Err(PlannerError::Syntax {
                        message: "INSERT has more expressions than target columns".to_owned(),
                        position: position(row[columns.len()].span),
                    });
                }
                if has_column_list && row.len() < columns.len() {
                    return Err(PlannerError::Syntax {
                        message: "INSERT has more target columns than expressions".to_owned(),
                        position: position(stmt.columns[row.len()].span),
                    });
                }
                let mut ctx = Ctx::empty(catalog);
                ctx.ctes = local_ctes.clone();
                ctx.clause = Clause::Values;
                ctx.allow_windows = false;
                let mut analyzed_row = Vec::with_capacity(columns.len());
                for (expr, column) in row.iter().zip(&columns) {
                    let analyzed = analyze_expr(expr, &ctx, false)?;
                    let analyzed = coerce_to_target_column(
                        catalog,
                        rte.relation_oid,
                        column,
                        analyzed,
                        position(expr.span),
                    )?;
                    analyzed_row.push(analyzed);
                }
                // Without a column list, PostgreSQL lets a row name fewer
                // values than the table has columns; the rest are defaulted.
                analyzed_row.resize(columns.len(), Expr::Default);
                expand_insert_defaults(catalog, relation, &columns, &mut analyzed_row);
                analyzed_rows.push(analyzed_row);
            }
            InsertSource::Values(analyzed_rows)
        }
        SqlInsertSource::Select(select) => {
            let mut analyzed = analyze_select_levels(catalog, select, &[], &local_ctes)?;
            let count = analyzed.target_list.len();
            if count > columns.len() {
                return Err(PlannerError::Syntax {
                    message: "INSERT has more expressions than target columns".to_owned(),
                    position: select_target_position(select, columns.len()),
                });
            }
            if has_column_list && count < columns.len() {
                return Err(PlannerError::Syntax {
                    message: "INSERT has more target columns than expressions".to_owned(),
                    position: position(stmt.columns[count].span),
                });
            }
            for (entry, column) in analyzed.target_list.iter_mut().zip(&columns) {
                let expr = entry.expr.clone();
                entry.expr =
                    coerce_to_target_column(catalog, rte.relation_oid, column, expr, None)?;
            }
            InsertSource::Select(Box::new(analyzed))
        }
        SqlInsertSource::DefaultValues => {
            let mut row: Vec<Expr> = columns.iter().map(|_| Expr::Default).collect();
            expand_insert_defaults(catalog, relation, &columns, &mut row);
            InsertSource::Values(vec![row])
        }
    };

    let on_conflict = match &stmt.on_conflict {
        None => None,
        Some(on_conflict) => {
            let target = match &on_conflict.target {
                None => catalog
                    .indexes_on(relation.oid)
                    .filter(|index| index.unique && index.predicate.is_none())
                    .min_by_key(|index| if index.primary { 0 } else { 1 })
                    .and_then(|index| {
                        let columns: Vec<ResolvedColumn> = index
                            .columns
                            .iter()
                            .map(|attnum| {
                                rte.columns
                                    .iter()
                                    .find(|column| column.attnum == *attnum)
                                    .cloned()
                            })
                            .collect::<Option<Vec<_>>>()?;
                        (!columns.is_empty()).then_some(OnConflictTarget::Columns(columns))
                    }),
                Some(sql::ConflictTarget::Columns(idents)) => Some(OnConflictTarget::Columns(
                    idents
                        .iter()
                        .map(|ident| {
                            resolve_target_column(
                                &rte,
                                std::slice::from_ref(&sql::Ident {
                                    value: ident.value.clone(),
                                    quoted: ident.quoted,
                                    span: ident.span,
                                }),
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                )),
                Some(sql::ConflictTarget::Expressions(_)) => None,
                Some(sql::ConflictTarget::Constraint(name)) => {
                    let constraint = catalog
                        .constraints_on(relation.oid)
                        .find(|constraint| constraint.name == name.value)
                        .ok_or_else(|| PlannerError::UndefinedObject {
                            name: format!(
                                "constraint \"{}\" for table \"{}\"",
                                name.value, relation.name
                            ),
                            position: position(name.span),
                        })?;
                    let columns: Vec<ResolvedColumn> = constraint
                        .columns
                        .iter()
                        .map(|attnum| {
                            rte.columns
                                .iter()
                                .find(|column| column.attnum == *attnum)
                                .cloned()
                                .ok_or_else(|| PlannerError::UndefinedColumn {
                                    name: format!("constraint column {attnum}"),
                                    position: position(name.span),
                                })
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    Some(OnConflictTarget::Columns(columns))
                }
            };
            let mut excluded = rte.clone();
            excluded.rte_index = 2;
            excluded.alias = "excluded".to_owned();
            excluded.relation_name = "excluded".to_owned();
            excluded.relation_oid = rusty_catalog::Oid::INVALID;
            let conflict_rtable = [rte.clone(), excluded];
            let conflict_ctx = Ctx::new(catalog, &conflict_rtable, &[]);
            let action = match &on_conflict.action {
                sql::ConflictAction::DoNothing => OnConflictAction::DoNothing,
                sql::ConflictAction::DoUpdate {
                    assignments,
                    where_clause,
                } => {
                    let mut resolved = Vec::with_capacity(assignments.len());
                    for assignment in assignments {
                        let column = resolve_target_column(&rte, &assignment.target)?;
                        if resolved
                            .iter()
                            .any(|existing: &Assignment| existing.column.attnum == column.attnum)
                        {
                            return Err(PlannerError::Syntax {
                                message: format!(
                                    "multiple assignments to same column \"{}\"",
                                    column.name
                                ),
                                position: position(assignment.target[0].span),
                            });
                        }
                        let value = analyze_expr(&assignment.value, &conflict_ctx, false)?;
                        let value = coerce_to_target_column(
                            catalog,
                            rte.relation_oid,
                            &column,
                            value,
                            position(assignment.value.span),
                        )?;
                        resolved.push(Assignment { column, value });
                    }
                    let where_clause = match where_clause {
                        Some(where_clause) => {
                            let analyzed = analyze_expr(where_clause, &conflict_ctx, false)?;
                            Some(analyze_boolean(
                                analyzed,
                                where_clause.span,
                                "ON CONFLICT WHERE",
                            )?)
                        }
                        None => None,
                    };
                    OnConflictAction::DoUpdate {
                        assignments: resolved,
                        where_clause,
                    }
                }
            };
            Some(OnConflictPlan { target, action })
        }
    };

    let mut returning_ctx = Ctx::new(catalog, std::slice::from_ref(&rte), &[]);
    returning_ctx.ctes = local_ctes.clone();
    returning_ctx.clause = Clause::Returning;
    returning_ctx.allow_windows = false;
    returning_ctx.returning = Some(ReturningContext { default_new: true });
    let returning = analyze_target_list(&stmt.returning, &returning_ctx, None, false)?;

    let mut query = InsertQuery {
        relation: rte,
        columns,
        source,
        on_conflict,
        returning,
        ctes: local_ctes,
    };
    let mut counts = std::collections::BTreeMap::new();
    match &query.source {
        InsertSource::Values(rows) => {
            for row in rows {
                for expr in row {
                    count_cte_references_in_expr(expr, &mut counts);
                }
            }
        }
        InsertSource::Select(select) => count_cte_references_in_query(select, &mut counts),
    }
    for entry in &query.returning {
        count_cte_references_in_expr(&entry.expr, &mut counts);
    }
    finalize_ctes_list(&mut query.ctes, &counts);
    let ctes = query.ctes.clone();
    if let InsertSource::Select(select) = &mut query.source {
        apply_cte_materialization_in_query(select, &ctes);
    }
    Ok(query)
}

/// Replaces `DEFAULT` expressions in an `INSERT` row with the target
/// column's default.
///
/// A column without a catalog default gets a typed `NULL`, which is exactly
/// what PostgreSQL's executor inserts. When a default exists but cannot be
/// analyzed (for example `nextval(...)` with a type the planner does not
/// know), the `DEFAULT` is kept so the executor can decide.
fn expand_insert_defaults(
    catalog: &Catalog,
    relation: &Relation,
    columns: &[ResolvedColumn],
    row: &mut [Expr],
) {
    for (expr, column) in row.iter_mut().zip(columns) {
        if !matches!(expr, Expr::Default) {
            continue;
        }
        let default_expr = relation
            .visible_attributes()
            .find(|attribute| attribute.attnum == column.attnum)
            .and_then(|attribute| attribute.default_expr.as_deref());
        match default_expr {
            Some(text) => {
                if let Some(analyzed) = analyze_default_expression(catalog, text, column.type_oid) {
                    *expr = analyzed;
                }
            }
            None => {
                *expr = Expr::Const(Const {
                    value: ConstValue::Null,
                    const_type: column.type_oid,
                });
            }
        }
    }
}

/// Parses and analyzes one catalog default expression, coercing it to the
/// column type. Returns `None` when the text cannot be handled.
fn analyze_default_expression(catalog: &Catalog, text: &str, target: u32) -> Option<Expr> {
    let statements = rusty_sql::parse_sql(&format!("SELECT {text}")).ok()?;
    let Some(Statement::Select(select)) = statements.first() else {
        return None;
    };
    let SelectBody::Simple(simple) = &select.body else {
        return None;
    };
    let Some(SelectItem {
        kind: SelectItemKind::Expr(expr),
        ..
    }) = simple.targets.first()
    else {
        return None;
    };
    let analyzed = analyze_expr(expr, &Ctx::empty(catalog), false).ok()?;
    crate::types::coerce_to(analyzed, target, None).ok()
}

/// Best-effort source position of the `index`-th output expression of an
/// `INSERT ... SELECT` source.
fn select_target_position(select: &SelectStmt, index: usize) -> Option<usize> {
    let mut body = &select.body;
    while let SelectBody::Nested(inner) = body {
        body = &inner.body;
    }
    match body {
        SelectBody::Simple(simple) => simple
            .targets
            .get(index)
            .map(|item| item.span.start + 1)
            .or_else(|| position(select.span)),
        SelectBody::SetOp(_) | SelectBody::Nested(_) | SelectBody::Values { .. } => {
            position(select.span)
        }
    }
}

fn analyze_update(catalog: &Catalog, stmt: &sql::UpdateStmt) -> Result<UpdateQuery, PlannerError> {
    let local_ctes = analyze_with_clause(catalog, stmt.with.as_ref(), &[], &[])?;
    let relation = resolve_relation(catalog, &stmt.table)?;
    let mut target = base_rte(catalog, relation, 1)?;
    if let Some(alias) = &stmt.alias {
        target.alias = alias.value.clone();
    }
    let target_column = target.clone();
    let mut rtable = vec![target];
    let from_tree = analyze_from_items(catalog, &stmt.from, &mut rtable, &[], &local_ctes)?;
    let jointree = if matches!(from_tree, JoinTree::Empty) {
        JoinTree::RangeTblRef(1)
    } else {
        JoinTree::Join(Box::new(JoinNode {
            join_type: JoinType::Cross,
            left: JoinTree::RangeTblRef(1),
            right: from_tree,
            quals: Vec::new(),
            using_columns: Vec::new(),
        }))
    };

    let mut ctx = Ctx::new(catalog, &rtable, &[]);
    ctx.ctes = local_ctes.clone();
    let update_ctx = ctx.in_clause_no_windows(Clause::Update);
    let mut assignments = Vec::with_capacity(stmt.assignments.len());
    for assignment in &stmt.assignments {
        let column = resolve_target_column(&target_column, &assignment.target)?;
        if assignments
            .iter()
            .any(|existing: &Assignment| existing.column.attnum == column.attnum)
        {
            return Err(PlannerError::Syntax {
                message: format!("multiple assignments to same column \"{}\"", column.name),
                position: position(assignment.target[0].span),
            });
        }
        let value = analyze_expr(&assignment.value, &update_ctx, false)?;
        let value = coerce_to_target_column(
            catalog,
            target_column.relation_oid,
            &column,
            value,
            position(assignment.value.span),
        )?;
        assignments.push(Assignment { column, value });
    }

    let where_clause = match &stmt.selection {
        Some(selection) => {
            let where_ctx = ctx.in_clause_no_windows(Clause::Where);
            let analyzed = analyze_expr(selection, &where_ctx, false)?;
            Some(analyze_boolean(analyzed, selection.span, "WHERE")?)
        }
        None => None,
    };

    let mut returning_ctx = ctx.in_clause_no_windows(Clause::Returning);
    returning_ctx.returning = Some(ReturningContext { default_new: true });
    let returning = analyze_target_list(&stmt.returning, &returning_ctx, None, false)?;

    let mut query = UpdateQuery {
        relation: rtable[0].clone(),
        rtable,
        jointree,
        assignments,
        where_clause,
        returning,
        ctes: local_ctes,
    };
    let mut counts = std::collections::BTreeMap::new();
    count_cte_references_in_rtable(&query.rtable, &mut counts);
    for assignment in &query.assignments {
        count_cte_references_in_expr(&assignment.value, &mut counts);
    }
    if let Some(where_clause) = &query.where_clause {
        count_cte_references_in_expr(where_clause, &mut counts);
    }
    for entry in &query.returning {
        count_cte_references_in_expr(&entry.expr, &mut counts);
    }
    finalize_ctes_list(&mut query.ctes, &counts);
    let ctes = query.ctes.clone();
    apply_cte_materialization(&mut query.rtable, &ctes);
    Ok(query)
}

fn analyze_delete(catalog: &Catalog, stmt: &sql::DeleteStmt) -> Result<DeleteQuery, PlannerError> {
    let local_ctes = analyze_with_clause(catalog, stmt.with.as_ref(), &[], &[])?;
    let relation = resolve_relation(catalog, &stmt.table)?;
    let mut target = base_rte(catalog, relation, 1)?;
    if let Some(alias) = &stmt.alias {
        target.alias = alias.value.clone();
    }
    let mut rtable = vec![target];
    let using_tree = analyze_from_items(catalog, &stmt.using, &mut rtable, &[], &local_ctes)?;
    let jointree = if matches!(using_tree, JoinTree::Empty) {
        JoinTree::RangeTblRef(1)
    } else {
        JoinTree::Join(Box::new(JoinNode {
            join_type: JoinType::Cross,
            left: JoinTree::RangeTblRef(1),
            right: using_tree,
            quals: Vec::new(),
            using_columns: Vec::new(),
        }))
    };

    let mut ctx = Ctx::new(catalog, &rtable, &[]);
    ctx.ctes = local_ctes.clone();
    let where_clause = match &stmt.selection {
        Some(selection) => {
            let where_ctx = ctx.in_clause_no_windows(Clause::Where);
            let analyzed = analyze_expr(selection, &where_ctx, false)?;
            Some(analyze_boolean(analyzed, selection.span, "WHERE")?)
        }
        None => None,
    };

    let mut returning_ctx = ctx.in_clause_no_windows(Clause::Returning);
    returning_ctx.returning = Some(ReturningContext { default_new: false });
    let returning = analyze_target_list(&stmt.returning, &returning_ctx, None, false)?;

    let mut query = DeleteQuery {
        relation: rtable[0].clone(),
        rtable,
        jointree,
        where_clause,
        returning,
        ctes: local_ctes,
    };
    let mut counts = std::collections::BTreeMap::new();
    count_cte_references_in_rtable(&query.rtable, &mut counts);
    if let Some(where_clause) = &query.where_clause {
        count_cte_references_in_expr(where_clause, &mut counts);
    }
    for entry in &query.returning {
        count_cte_references_in_expr(&entry.expr, &mut counts);
    }
    finalize_ctes_list(&mut query.ctes, &counts);
    let ctes = query.ctes.clone();
    apply_cte_materialization(&mut query.rtable, &ctes);
    Ok(query)
}

#[cfg(test)]
mod tests {
    use super::{analyze_statement, output_name};
    use crate::query::{ConstValue, Expr, InsertSource, Query};
    use rusty_catalog::{BOOTSTRAP_SUPERUSER, Catalog, PUBLIC_NAMESPACE, RelKind};
    use rusty_types::oid::{OID_INT4, OID_TEXT};

    fn catalog() -> Catalog {
        let mut catalog = Catalog::bootstrap().unwrap();
        let relation = catalog
            .create_relation(
                PUBLIC_NAMESPACE,
                "users",
                RelKind::Table,
                BOOTSTRAP_SUPERUSER,
            )
            .unwrap();
        catalog
            .add_attribute(
                relation,
                rusty_catalog::Attribute::new("id", rusty_catalog::Oid::new(OID_INT4), 1)
                    .unwrap()
                    .with_not_null(true),
            )
            .unwrap();
        catalog
            .add_attribute(
                relation,
                rusty_catalog::Attribute::new("name", rusty_catalog::Oid::new(OID_TEXT), 2)
                    .unwrap(),
            )
            .unwrap();
        catalog
    }

    fn select(catalog: &Catalog, sql: &str) -> crate::query::SelectQuery {
        match analyze_statement(catalog, sql).unwrap() {
            Query::Select(query) => query,
            other => panic!("expected SELECT, got {other:?}"),
        }
    }

    #[test]
    fn simple_select_resolves_columns() {
        let catalog = catalog();
        let query = select(&catalog, "SELECT id, name FROM users");
        assert_eq!(query.rtable.len(), 1);
        assert_eq!(query.target_list.len(), 2);
        assert_eq!(query.target_list[0].name, "id");
        assert_eq!(query.target_list[0].type_oid(), OID_INT4);
        assert_eq!(query.target_list[1].type_oid(), OID_TEXT);
    }

    #[test]
    fn star_expands_all_columns() {
        let catalog = catalog();
        let query = select(&catalog, "SELECT * FROM users");
        assert_eq!(query.target_list.len(), 2);
        assert_eq!(query.target_list[0].name, "id");
        assert_eq!(query.target_list[1].name, "name");
    }

    #[test]
    fn qualified_star_expands_one_relation() {
        let catalog = catalog();
        let query = select(&catalog, "SELECT users.* FROM users");
        assert_eq!(query.target_list.len(), 2);
    }

    #[test]
    fn alias_is_used_for_column_resolution() {
        let catalog = catalog();
        let query = select(&catalog, "SELECT u.id FROM users AS u");
        assert_eq!(query.rtable[0].alias, "u");
        assert_eq!(query.target_list[0].name, "id");
    }

    #[test]
    fn undefined_table_is_42p01() {
        let catalog = catalog();
        let err = analyze_statement(&catalog, "SELECT * FROM missing").unwrap_err();
        assert_eq!(err.code(), "42P01");
        assert!(err.to_string().contains("missing"));
    }

    #[test]
    fn undefined_column_is_42703() {
        let catalog = catalog();
        let err = analyze_statement(&catalog, "SELECT nope FROM users").unwrap_err();
        assert_eq!(err.code(), "42703");
    }

    #[test]
    fn duplicate_alias_is_42712() {
        let catalog = catalog();
        let err = analyze_statement(&catalog, "SELECT * FROM users u, users u").unwrap_err();
        assert_eq!(err.code(), "42712");
        assert!(
            err.to_string()
                .starts_with("table name \"u\" specified more than once")
        );
    }

    #[test]
    fn ambiguous_column_is_42702() {
        let catalog = catalog();
        let err = analyze_statement(&catalog, "SELECT id FROM users u, users v").unwrap_err();
        assert_eq!(err.code(), "42702");
    }

    #[test]
    fn where_must_be_boolean() {
        let catalog = catalog();
        let err = analyze_statement(&catalog, "SELECT id FROM users WHERE id").unwrap_err();
        assert_eq!(err.code(), "42804");
    }

    #[test]
    fn subquery_in_from_is_analyzed() {
        let catalog = catalog();
        let query = select(&catalog, "SELECT * FROM (SELECT 1) s");
        assert_eq!(query.rtable.len(), 1);
        assert!(query.rtable[0].subquery.is_some());
    }

    #[test]
    fn scalar_subquery_is_analyzed() {
        let catalog = catalog();
        let query = select(&catalog, "SELECT (SELECT 1) FROM users");
        assert!(matches!(query.target_list[0].expr, Expr::ScalarSubquery(_)));
    }

    #[test]
    fn order_by_alias_and_position() {
        let catalog = catalog();
        let query = select(&catalog, "SELECT id AS x FROM users ORDER BY x DESC");
        assert_eq!(query.sort_clause.len(), 1);
        assert!(!query.sort_clause[0].ascending);
        assert!(query.sort_clause[0].nulls_first);
        let query = select(&catalog, "SELECT id FROM users ORDER BY 1");
        assert_eq!(query.sort_clause.len(), 1);
    }

    #[test]
    fn group_by_rejects_ungrouped_columns() {
        let catalog = catalog();
        let err = analyze_statement(&catalog, "SELECT id, count(*) FROM users").unwrap_err();
        assert_eq!(err.code(), "42803");
        let query = select(&catalog, "SELECT id, count(*) FROM users GROUP BY id");
        assert_eq!(query.group_by.len(), 1);
    }

    #[test]
    fn output_names_are_derived_or_defaulted() {
        let catalog = catalog();
        let query = select(&catalog, "SELECT id + 1, count(*) FROM users GROUP BY id");
        assert_eq!(query.target_list[0].name, "?column?");
        assert_eq!(query.target_list[1].name, "count");
        assert_eq!(output_name(&Expr::Default), "?column?");
    }

    fn insert_query(catalog: &Catalog, sql: &str) -> crate::query::InsertQuery {
        match analyze_statement(catalog, sql).unwrap() {
            Query::Insert(insert) => insert,
            other => panic!("expected INSERT, got {other:?}"),
        }
    }

    #[test]
    fn insert_without_column_list_defaults_missing_values() {
        let catalog = catalog();
        let insert = insert_query(&catalog, "INSERT INTO users VALUES (1)");
        assert_eq!(insert.columns.len(), 2);
        let InsertSource::Values(rows) = insert.source else {
            panic!("expected VALUES");
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].len(), 2);
        // `name` has no catalog default, so the missing value is a typed NULL.
        assert!(matches!(
            &rows[0][1],
            Expr::Const(constant) if constant.value == ConstValue::Null
        ));
        assert_eq!(rows[0][1].expr_type(), OID_TEXT);
    }

    #[test]
    fn insert_default_uses_the_catalog_default() {
        let mut catalog = catalog();
        let relation = catalog
            .create_relation(
                PUBLIC_NAMESPACE,
                "defaults",
                RelKind::Table,
                BOOTSTRAP_SUPERUSER,
            )
            .unwrap();
        catalog
            .add_attribute(
                relation,
                rusty_catalog::Attribute::new("a", rusty_catalog::Oid::new(OID_INT4), 1)
                    .unwrap()
                    .with_default("42"),
            )
            .unwrap();
        catalog
            .add_attribute(
                relation,
                rusty_catalog::Attribute::new("b", rusty_catalog::Oid::new(OID_TEXT), 2).unwrap(),
            )
            .unwrap();
        let insert = insert_query(&catalog, "INSERT INTO defaults VALUES (DEFAULT, DEFAULT)");
        let InsertSource::Values(rows) = insert.source else {
            panic!("expected VALUES");
        };
        assert!(matches!(
            &rows[0][0],
            Expr::Const(constant) if constant.value == ConstValue::Number("42".to_owned())
        ));
        assert!(matches!(
            &rows[0][1],
            Expr::Const(constant) if constant.value == ConstValue::Null
        ));
    }

    #[test]
    fn insert_with_column_list_requires_equal_counts() {
        let catalog = catalog();
        let err =
            analyze_statement(&catalog, "INSERT INTO users (id, name) VALUES (1)").unwrap_err();
        assert_eq!(err.code(), "42601");
        assert!(
            err.to_string()
                .starts_with("INSERT has more target columns than expressions")
        );
        // The position points at the first column without an expression.
        assert_eq!(err.position(), Some(24));
        let err = analyze_statement(&catalog, "INSERT INTO users (id) VALUES (1, 2)").unwrap_err();
        assert!(
            err.to_string()
                .starts_with("INSERT has more expressions than target columns")
        );
    }

    #[test]
    fn insert_select_checks_column_counts() {
        let catalog = catalog();
        let err = analyze_statement(&catalog, "INSERT INTO users (id, name) SELECT 1").unwrap_err();
        assert!(
            err.to_string()
                .starts_with("INSERT has more target columns than expressions")
        );
        let err = analyze_statement(&catalog, "INSERT INTO users (id) SELECT 1, 2").unwrap_err();
        assert!(
            err.to_string()
                .starts_with("INSERT has more expressions than target columns")
        );
        // Without a column list a shorter select is allowed.
        analyze_statement(&catalog, "INSERT INTO users SELECT 1").unwrap();
    }

    #[test]
    fn insert_unknown_target_column_names_the_relation() {
        let catalog = catalog();
        let err = analyze_statement(&catalog, "INSERT INTO users (nope) VALUES (1)").unwrap_err();
        assert_eq!(err.code(), "42703");
        assert!(
            err.to_string()
                .starts_with("column \"nope\" of relation \"users\" does not exist")
        );
    }

    #[test]
    fn insert_values_lists_must_have_the_same_length() {
        let catalog = catalog();
        let err =
            analyze_statement(&catalog, "INSERT INTO users VALUES (1, 'a'), (2)").unwrap_err();
        assert_eq!(err.code(), "42601");
        assert!(
            err.to_string()
                .starts_with("VALUES lists must all be the same length")
        );
    }

    #[test]
    fn update_set_targets_are_plain_columns() {
        let catalog = catalog();
        let err = analyze_statement(&catalog, "UPDATE users SET nope = 1").unwrap_err();
        assert_eq!(err.code(), "42703");
        assert!(
            err.to_string()
                .starts_with("column \"nope\" of relation \"users\" does not exist")
        );
        let err = analyze_statement(&catalog, "UPDATE users SET users.id = 1").unwrap_err();
        assert!(
            err.to_string()
                .starts_with("column \"users\" of relation \"users\" does not exist")
        );
        let err = analyze_statement(&catalog, "UPDATE users SET id.field = 1").unwrap_err();
        assert_eq!(err.code(), "42804");
        assert!(err.to_string().contains("is not a composite type"));
    }

    #[test]
    fn order_by_and_group_by_ordinals() {
        let catalog = catalog();
        let err = analyze_statement(&catalog, "SELECT id FROM users ORDER BY 1.5").unwrap_err();
        assert_eq!(err.code(), "42601");
        assert!(
            err.to_string()
                .starts_with("non-integer constant in ORDER BY")
        );
        let err = analyze_statement(&catalog, "SELECT id FROM users ORDER BY 0").unwrap_err();
        assert_eq!(err.code(), "42P10");
        assert!(
            err.to_string()
                .starts_with("ORDER BY position 0 is not in select list")
        );
        let err = analyze_statement(&catalog, "SELECT id FROM users ORDER BY -1").unwrap_err();
        assert!(
            err.to_string()
                .starts_with("ORDER BY position -1 is not in select list")
        );
        let err = analyze_statement(&catalog, "SELECT id FROM users GROUP BY 2").unwrap_err();
        assert!(
            err.to_string()
                .starts_with("GROUP BY position 2 is not in select list")
        );
    }

    #[test]
    fn order_by_ambiguous_output_name() {
        let catalog = catalog();
        let err = analyze_statement(&catalog, "SELECT id AS x, name AS x FROM users ORDER BY x")
            .unwrap_err();
        assert_eq!(err.code(), "42702");
        assert!(err.to_string().starts_with("ORDER BY \"x\" is ambiguous"));
        let err = analyze_statement(&catalog, "SELECT id AS x, name AS x FROM users GROUP BY x")
            .unwrap_err();
        assert_eq!(err.code(), "42702");
        assert!(err.to_string().starts_with("GROUP BY \"x\" is ambiguous"));
    }

    #[test]
    fn distinct_order_by_must_appear_in_select_list() {
        let catalog = catalog();
        let err =
            analyze_statement(&catalog, "SELECT DISTINCT id FROM users ORDER BY name").unwrap_err();
        assert_eq!(err.code(), "42P10");
        assert!(
            err.to_string().starts_with(
                "for SELECT DISTINCT, ORDER BY expressions must appear in select list"
            )
        );
        analyze_statement(
            &catalog,
            "SELECT DISTINCT id, name FROM users ORDER BY name",
        )
        .unwrap();
    }

    #[test]
    fn set_operations_resolve_unknown_to_text() {
        let catalog = catalog();
        let query = select(&catalog, "SELECT 'a' UNION SELECT 'b'");
        assert_eq!(query.target_list[0].type_oid(), OID_TEXT);
        let query = select(&catalog, "SELECT NULL INTERSECT SELECT NULL");
        assert_eq!(query.target_list[0].type_oid(), OID_TEXT);
    }

    #[test]
    fn order_by_in_grouped_query_must_be_grouped() {
        let catalog = catalog();
        let err =
            analyze_statement(&catalog, "SELECT count(*) FROM users ORDER BY name").unwrap_err();
        assert_eq!(err.code(), "42803");
        assert!(
            err.to_string()
                .starts_with("column \"users.name\" must appear in the GROUP BY clause")
        );
        let err =
            analyze_statement(&catalog, "SELECT id FROM users ORDER BY count(*)").unwrap_err();
        assert_eq!(err.code(), "42803");
        // An aggregate's output alias is a valid sort key.
        analyze_statement(&catalog, "SELECT count(*) AS c FROM users ORDER BY c").unwrap();
    }

    #[test]
    fn unknown_outputs_resolve_to_text() {
        let catalog = catalog();
        let query = select(&catalog, "SELECT 'a', NULL");
        assert_eq!(query.target_list[0].type_oid(), OID_TEXT);
        assert_eq!(query.target_list[1].type_oid(), OID_TEXT);
    }

    #[test]
    fn update_rejects_multiple_assignments_to_one_column() {
        let catalog = catalog();
        let err = analyze_statement(&catalog, "UPDATE users SET id = 1, id = 2").unwrap_err();
        assert_eq!(err.code(), "42601");
        assert!(
            err.to_string()
                .starts_with("multiple assignments to same column \"id\"")
        );
    }

    #[test]
    fn join_using_rejects_repeated_columns() {
        let catalog = catalog();
        let err = analyze_statement(
            &catalog,
            "SELECT * FROM users u JOIN users v USING (id, id)",
        )
        .unwrap_err();
        assert_eq!(err.code(), "42701");
        assert!(
            err.to_string()
                .starts_with("column \"id\" appears more than once in USING clause")
        );
    }

    #[test]
    fn distinct_on_resolves_ordinals_and_aliases() {
        let catalog = catalog();
        let query = select(&catalog, "SELECT DISTINCT ON (1) id FROM users ORDER BY id");
        assert_eq!(query.distinct_on.len(), 1);
        let query = select(
            &catalog,
            "SELECT DISTINCT ON (x) id AS x FROM users ORDER BY x",
        );
        assert_eq!(query.distinct_on[0], query.target_list[0].expr);
        let err = analyze_statement(&catalog, "SELECT DISTINCT ON (2) id FROM users ORDER BY id")
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("DISTINCT ON position 2 is not in select list")
        );
    }

    #[test]
    fn duplicate_cte_names_are_42712() {
        let catalog = catalog();
        let err = analyze_statement(
            &catalog,
            "WITH x AS (SELECT 1), x AS (SELECT 2) SELECT * FROM x",
        )
        .unwrap_err();
        assert_eq!(err.code(), "42712");
        assert!(
            err.to_string()
                .starts_with("WITH query name \"x\" specified more than once")
        );
    }

    #[test]
    fn set_operation_order_by_only_uses_output_columns() {
        let catalog = catalog();
        let query = select(
            &catalog,
            "SELECT id FROM users UNION SELECT id FROM users ORDER BY id",
        );
        assert_eq!(query.sort_clause.len(), 1);
        let err = analyze_statement(
            &catalog,
            "SELECT id FROM users UNION SELECT id FROM users ORDER BY name",
        )
        .unwrap_err();
        assert_eq!(err.code(), "42703");
        let err = analyze_statement(
            &catalog,
            "SELECT id FROM users UNION SELECT id FROM users ORDER BY id + 1",
        )
        .unwrap_err();
        assert_eq!(err.code(), "0A000");
        assert!(
            err.to_string()
                .starts_with("invalid UNION/INTERSECT/EXCEPT ORDER BY clause")
        );
    }

    #[test]
    fn coalesce_all_nulls_resolves_to_text() {
        let catalog = catalog();
        let query = select(&catalog, "SELECT COALESCE(NULL, NULL)");
        assert_eq!(query.target_list[0].expr.expr_type(), OID_TEXT);
    }

    #[test]
    fn nullif_all_nulls_resolves_to_text() {
        let catalog = catalog();
        let query = select(&catalog, "SELECT NULLIF(NULL, NULL)");
        assert_eq!(query.target_list[0].expr.expr_type(), OID_TEXT);
    }

    #[test]
    fn case_all_null_results_resolve_to_text() {
        let catalog = catalog();
        let query = select(&catalog, "SELECT CASE WHEN true THEN NULL ELSE NULL END");
        assert_eq!(query.target_list[0].expr.expr_type(), OID_TEXT);
    }

    #[test]
    fn simple_case_coerces_operand_to_common_type() {
        let catalog = catalog();
        let query = select(
            &catalog,
            "SELECT CASE 1::smallint WHEN 1::integer THEN 'ok' ELSE 'bad' END",
        );
        match &query.target_list[0].expr {
            Expr::Case { operand, whens, .. } => {
                let operand = operand.as_ref().expect("simple CASE operand");
                assert_eq!(operand.expr_type(), OID_INT4);
                assert_eq!(whens[0].0.expr_type(), OID_INT4);
            }
            other => panic!("expected CASE, got {other:?}"),
        }
    }
}
