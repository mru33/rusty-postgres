//! `EXPLAIN` text rendering in PostgreSQL's style.
//!
//! Output uses PostgreSQL's layout: the root node has no arrow, each child is
//! prefixed with `->  ` and indented six more spaces per level, and node
//! details (`Filter:`, `Hash Cond:`, `Sort Key:`, ...) sit two spaces deeper
//! than their node. Costs are printed as `cost=startup..total rows=N width=W`
//! with two decimals for costs and integer rows.

use std::fmt::Write as _;

use crate::plan::{Plan, PlanColumn};
use crate::query::{Expr, JoinType, UnaryKind};
use crate::types::{OID_UNKNOWN, type_name};

/// Renders a plan as `EXPLAIN` output.
#[must_use]
pub fn explain(plan: &Plan) -> String {
    let mut out = String::new();
    render(plan, 0, &mut out);
    out
}

/// Alias for [`explain`] used by callers that prefer an explicit name.
#[must_use]
pub fn explain_plan(plan: &Plan) -> String {
    explain(plan)
}

/// Formats a row estimate the way PostgreSQL does: a rounded integer with a
/// minimum of one for any non-zero estimate.
#[must_use]
pub fn format_rows(rows: f64) -> String {
    if !rows.is_finite() || rows <= 0.0 {
        return "0".to_owned();
    }
    let rounded = rows.round();
    if rounded < 1.0 {
        "1".to_owned()
    } else {
        format!("{rounded:.0}")
    }
}

fn node_prefix(depth: usize) -> String {
    if depth == 0 {
        String::new()
    } else {
        format!("{}->  ", " ".repeat(2 + 6 * (depth - 1)))
    }
}

fn detail_indent(depth: usize) -> String {
    " ".repeat(2 + 6 * depth)
}

fn render(plan: &Plan, depth: usize, out: &mut String) {
    match plan {
        Plan::InitPlan(node) => {
            let _ = writeln!(
                out,
                "{}InitPlan {} (returns $0)",
                detail_indent(depth),
                node.id
            );
            render(&node.subplan, depth + 1, out);
            render(&node.parent, depth, out);
            return;
        }
        Plan::SubPlan(node) => {
            let _ = writeln!(out, "{}SubPlan {}", detail_indent(depth), node.id);
            render(&node.subplan, depth + 1, out);
            render(&node.parent, depth, out);
            return;
        }
        _ => {}
    }
    let _ = writeln!(
        out,
        "{}{}  (cost={:.2}..{:.2} rows={} width={})",
        node_prefix(depth),
        node_label(plan),
        plan.startup_cost(),
        plan.total_cost(),
        format_rows(plan.rows()),
        plan.width()
    );
    let indent = detail_indent(depth);
    for detail in node_details(plan) {
        let _ = writeln!(out, "{indent}{detail}");
    }
    if let Plan::HashJoin(join) = plan {
        render(&join.probe, depth + 1, out);
        let _ = writeln!(
            out,
            "{}Hash  (cost={:.2}..{:.2} rows={} width={})",
            node_prefix(depth + 1),
            join.build.startup_cost(),
            join.build.total_cost(),
            format_rows(join.build.rows()),
            join.build.width()
        );
        render(&join.build, depth + 2, out);
    } else {
        for child in plan.children() {
            render(child, depth + 1, out);
        }
    }
}

/// Returns a node's PostgreSQL label and its detail lines (`Filter:`, ...).
#[must_use]
pub fn describe_node(plan: &Plan) -> (String, Vec<String>) {
    (node_label(plan), node_details(plan))
}

fn node_label(plan: &Plan) -> String {
    match plan {
        Plan::SeqScan(node) => {
            if node.alias == node.relation_name {
                format!("Seq Scan on {}", node.relation_name)
            } else {
                format!("Seq Scan on {} {}", node.relation_name, node.alias)
            }
        }
        Plan::Filter(_) => "Filter".to_owned(),
        Plan::IndexScan(node) => {
            format!("Index Scan using {} on {}", node.index_name, node.alias)
        }
        Plan::IndexOnlyScan(node) => {
            format!(
                "Index Only Scan using {} on {}",
                node.index_name, node.alias
            )
        }
        Plan::BitmapIndexScan(node) => format!("Bitmap Index Scan on {}", node.index_name),
        Plan::BitmapHeapScan(node) => format!("Bitmap Heap Scan on {}", node.alias),
        Plan::SubqueryScan(node) => format!("Subquery Scan on {}", node.alias),
        Plan::Unique(_) => "Unique".to_owned(),
        Plan::SetOp(node) => format!(
            "SetOp {}",
            match node.op {
                crate::query::SetOperationKind::Union => "Union",
                crate::query::SetOperationKind::Intersect => "Intersect",
                crate::query::SetOperationKind::Except => "Except",
            }
        ),
        Plan::Append(_) => "Append".to_owned(),
        Plan::SubPlan(_) => "SubPlan".to_owned(),
        Plan::InitPlan(_) => "InitPlan".to_owned(),
        Plan::Project(_) => "Project".to_owned(),
        Plan::Sort(_) => "Sort".to_owned(),
        Plan::Limit(_) => "Limit".to_owned(),
        Plan::NestedLoopJoin(_) => "Nested Loop".to_owned(),
        Plan::HashJoin(node) => match node.join_type {
            JoinType::Semi => "Hash Semi Join".to_owned(),
            JoinType::Anti => "Hash Anti Join".to_owned(),
            _ => "Hash Join".to_owned(),
        },
        Plan::MergeJoin(node) => match node.join_type {
            JoinType::Semi => "Merge Semi Join".to_owned(),
            JoinType::Anti => "Merge Anti Join".to_owned(),
            _ => "Merge Join".to_owned(),
        },
        Plan::Gather(_) => "Gather".to_owned(),
        Plan::HashAggregate(_) => "HashAggregate".to_owned(),
        Plan::Grouping(_) => "Grouping".to_owned(),
        Plan::CteScan(node) => format!("CTE Scan on {}", node.name),
        Plan::WorkTableScan(node) => format!("WorkTable Scan on {}", node.name),
        Plan::RecursiveUnion(_) => "Recursive Union".to_owned(),
        Plan::Result(_) => "Result".to_owned(),
        Plan::Values(_) => "Values Scan on \"*VALUES*\"".to_owned(),
        Plan::FunctionScan(node) => format!("Function Scan on {}", node.alias),
        Plan::WindowAgg(_) => "WindowAgg".to_owned(),
        Plan::CreateTable(node) => format!("Create Table on {}", node.relation_name),
        Plan::CreateSchema(node) => format!("Create Schema {}", node.name),
        Plan::CreateView(node) => format!("Create View {}", node.name),
        Plan::CreateIndex(node) => format!("Create Index {} on {}", node.name, node.relation_name),
        Plan::CreateSequence(node) => format!("Create Sequence {}", node.name),
        Plan::CreateType(node) => format!("Create Type {}", node.name),
        Plan::CreateDomain(node) => format!("Create Domain {}", node.name),
        Plan::DropObject(node) => format!("Drop {}", node.kind.as_str()),
        Plan::Truncate(node) => {
            if node.relation_names.len() == 1 {
                format!("Truncate on {}", node.relation_names[0])
            } else {
                "Truncate".to_owned()
            }
        }
        Plan::Insert(node) => format!("Insert on {}", node.relation_name),
        Plan::Update(node) => format!("Update on {}", node.relation_name),
        Plan::Delete(node) => format!("Delete on {}", node.relation_name),
        Plan::Merge(node) => format!("Merge on {}", node.relation_name),
    }
}

fn node_details(plan: &Plan) -> Vec<String> {
    match plan {
        Plan::SeqScan(node) => node
            .filter
            .as_ref()
            .map(|filter| vec![format!("Filter: {}", render_expr(filter))])
            .unwrap_or_default(),
        Plan::IndexScan(node) => index_details(&node.index_cond, node.filter.as_ref()),
        Plan::IndexOnlyScan(node) => {
            let mut details = index_details(&node.index_cond, node.filter.as_ref());
            details.push(format!("Heap Fetches: {}", format_rows(node.heap_fetches)));
            details
        }
        Plan::BitmapIndexScan(node) => vec![format!(
            "Index Cond: {}",
            node.index_cond
                .iter()
                .map(render_expr)
                .collect::<Vec<_>>()
                .join(" AND ")
        )],
        Plan::BitmapHeapScan(node) => {
            let mut details = Vec::new();
            if let Some(recheck) = &node.recheck_cond {
                details.push(format!("Recheck Cond: {}", render_expr(recheck)));
            }
            if let Some(filter) = &node.filter {
                details.push(format!("Filter: {}", render_expr(filter)));
            }
            details
        }
        Plan::SubqueryScan(node) => node
            .filter
            .as_ref()
            .map(|filter| vec![format!("Filter: {}", render_expr(filter))])
            .unwrap_or_default(),
        Plan::Unique(node) => vec![format!(
            "Sort Key: {}",
            node.keys
                .iter()
                .map(render_sort_key)
                .collect::<Vec<_>>()
                .join(", ")
        )],
        Plan::SetOp(_) | Plan::Append(_) | Plan::SubPlan(_) | Plan::InitPlan(_) => Vec::new(),
        Plan::Filter(node) => vec![format!("Filter: {}", render_expr(&node.predicate))],
        Plan::Project(node) => vec![format!(
            "Output: {}",
            node.target_list
                .iter()
                .map(|entry| render_expr(&entry.expr))
                .collect::<Vec<_>>()
                .join(", ")
        )],
        Plan::Sort(node) => vec![format!(
            "Sort Key: {}",
            node.sort_keys
                .iter()
                .map(render_sort_key)
                .collect::<Vec<_>>()
                .join(", ")
        )],
        Plan::Limit(_) | Plan::Values(_) | Plan::FunctionScan(_) => Vec::new(),
        Plan::WindowAgg(node) => {
            let mut details = Vec::new();
            if !node.partition_by.is_empty() {
                details.push(format!(
                    "Partition Key: {}",
                    node.partition_by
                        .iter()
                        .map(render_expr)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if !node.order_by.is_empty() {
                details.push(format!(
                    "Order Key: {}",
                    node.order_by
                        .iter()
                        .map(render_sort_key)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if let Some(first) = node.functions.first() {
                details.push(format!("Frame: {}", render_window_frame(&first.frame)));
            }
            details.push(format!(
                "Window Functions: {}",
                node.functions
                    .iter()
                    .map(render_window_function)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            details
        }
        Plan::CreateTable(node) => vec![format!("Access Method: {}", node.access_method)],
        Plan::CreateSchema(node) => {
            let mut details = Vec::new();
            if node.if_not_exists {
                details.push("If Not Exists: true".to_owned());
            }
            if let Some(auth) = &node.authorization {
                details.push(format!("Authorization: {auth}"));
            }
            details
        }
        Plan::CreateView(node) => {
            let mut details = Vec::new();
            if node.or_replace {
                details.push("Or Replace: true".to_owned());
            }
            details.push(format!("Schema: {}", node.namespace_name));
            details
        }
        Plan::CreateIndex(node) => {
            let mut details = vec![format!("Access Method: {}", node.access_method)];
            if node.unique {
                details.push("Unique: true".to_owned());
            }
            if node.concurrent {
                details.push("Concurrent: true".to_owned());
            }
            if node.if_not_exists {
                details.push("If Not Exists: true".to_owned());
            }
            if !node.columns.is_empty() {
                details.push(format!("Columns: {}", node.columns.join(", ")));
            }
            if node.has_predicate {
                details.push("Partial: true".to_owned());
            }
            details
        }
        Plan::CreateSequence(node) => {
            let mut details = vec![format!("Schema: {}", node.namespace_name)];
            if node.if_not_exists {
                details.push("If Not Exists: true".to_owned());
            }
            if node.temporary {
                details.push("Temporary: true".to_owned());
            }
            details
        }
        Plan::CreateType(node) => {
            let mut details = vec![format!("Schema: {}", node.namespace_name)];
            if !node.labels.is_empty() {
                details.push(format!("Labels: {}", node.labels.join(", ")));
            }
            details
        }
        Plan::CreateDomain(node) => {
            vec![
                format!("Schema: {}", node.namespace_name),
                format!("Base Type: {}", node.base_type_oid),
            ]
        }
        Plan::DropObject(node) => {
            let mut details = Vec::new();
            if node.if_exists {
                details.push("If Exists: true".to_owned());
            }
            if node.cascade {
                details.push("Cascade: true".to_owned());
            }
            if !node.names.is_empty() {
                details.push(format!("Objects: {}", node.names.join(", ")));
            }
            details
        }
        Plan::Truncate(node) => {
            let mut details = Vec::new();
            if node.cascade {
                details.push("Cascade: true".to_owned());
            }
            if let Some(restart) = node.restart_identity {
                details.push(format!(
                    "Identity: {}", 
                    if restart { "restart" } else { "continue" }
                ));
            }
            if !node.relation_names.is_empty() {
                details.push(format!("Tables: {}", node.relation_names.join(", ")));
            }
            details
        }
        Plan::NestedLoopJoin(node) => node
            .condition
            .as_ref()
            .map(|condition| vec![format!("Join Filter: {}", render_expr(condition))])
            .unwrap_or_default(),
        Plan::HashJoin(node) => {
            let mut details = Vec::new();
            if !node.hash_condition.is_empty() {
                details.push(format!(
                    "Hash Cond: {}",
                    node.hash_condition
                        .iter()
                        .map(|(probe, build)| format!(
                            "({} = {})",
                            render_expr(probe),
                            render_expr(build)
                        ))
                        .collect::<Vec<_>>()
                        .join(" AND ")
                ));
            }
            if let Some(filter) = &node.join_filter {
                details.push(format!("Join Filter: {}", render_expr(filter)));
            }
            details
        }
        Plan::MergeJoin(node) => {
            let mut details = Vec::new();
            if !node.merge_clauses.is_empty() {
                details.push(format!(
                    "Merge Cond: {}",
                    node.merge_clauses
                        .iter()
                        .map(|(left, right)| format!(
                            "({} = {})",
                            render_expr(left),
                            render_expr(right)
                        ))
                        .collect::<Vec<_>>()
                        .join(" AND ")
                ));
            }
            if let Some(filter) = &node.join_filter {
                details.push(format!("Join Filter: {}", render_expr(filter)));
            }
            details
        }
        Plan::Gather(node) => vec![format!("Workers Planned: {}", node.workers)],
        Plan::HashAggregate(node) => {
            if node.group_by.is_empty() {
                Vec::new()
            } else {
                vec![format!(
                    "Group Key: {}",
                    node.group_by
                        .iter()
                        .map(render_expr)
                        .collect::<Vec<_>>()
                        .join(", ")
                )]
            }
        }
        Plan::Grouping(node) => vec![
            format!(
                "Grouping Key: {}",
                node.group_by
                    .iter()
                    .map(render_expr)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            format!(
                "Grouping Masks: {}",
                node.set_masks
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ],
        Plan::RecursiveUnion(node) => vec![format!("Max Recursion Depth: {}", node.max_depth)],
        Plan::CteScan(_) | Plan::WorkTableScan(_) => Vec::new(),
        Plan::Result(node) => node
            .filter
            .as_ref()
            .map(|filter| vec![format!("One-Time Filter: {}", render_expr(filter))])
            .unwrap_or_default(),
        Plan::Insert(node) => returning_details(&node.returning),
        Plan::Update(node) => {
            let mut details = node
                .assignments
                .iter()
                .map(|assignment| {
                    format!(
                        "Set: {} = {}",
                        assignment.column.name,
                        render_expr(&assignment.value)
                    )
                })
                .collect::<Vec<_>>();
            details.extend(returning_details(&node.returning));
            details
        }
        Plan::Delete(node) => returning_details(&node.returning),
        Plan::Merge(node) => {
            let mut details = vec![format!("Merge Cond: {}", render_expr(&node.on))];
            details.extend(returning_details(&node.returning));
            details
        }
    }
}

fn index_details(index_cond: &[Expr], filter: Option<&Expr>) -> Vec<String> {
    let mut details = Vec::new();
    if !index_cond.is_empty() {
        details.push(format!(
            "Index Cond: {}",
            index_cond
                .iter()
                .map(render_expr)
                .collect::<Vec<_>>()
                .join(" AND ")
        ));
    }
    if let Some(filter) = filter {
        details.push(format!("Filter: {}", render_expr(filter)));
    }
    details
}

fn returning_details(returning: &[crate::query::TargetEntry]) -> Vec<String> {
    if returning.is_empty() {
        Vec::new()
    } else {
        vec![format!(
            "Returning: {}",
            returning
                .iter()
                .map(|entry| render_expr(&entry.expr))
                .collect::<Vec<_>>()
                .join(", ")
        )]
    }
}

fn render_window_function(function: &crate::plan::WindowFuncPlan) -> String {
    format!(
        "{}({})",
        function.name,
        if function.star {
            "*".to_owned()
        } else {
            function
                .args
                .iter()
                .map(render_expr)
                .collect::<Vec<_>>()
                .join(", ")
        }
    )
}

fn render_window_frame(frame: &crate::query::WindowFrame) -> String {
    let mut text = format!(
        "{} BETWEEN {} AND {}",
        frame.mode.as_str(),
        render_frame_bound(&frame.start),
        render_frame_bound(&frame.end)
    );
    if frame.exclusion != crate::query::WindowFrameExclusion::NoOthers {
        text.push_str(&format!(" EXCLUDE {}", frame.exclusion.as_str()));
    }
    text
}

fn render_frame_bound(bound: &crate::query::WindowFrameBound) -> String {
    use crate::query::WindowFrameBound;
    match bound {
        WindowFrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".to_owned(),
        WindowFrameBound::Preceding(expr) => format!("{} PRECEDING", render_expr(expr)),
        WindowFrameBound::CurrentRow => "CURRENT ROW".to_owned(),
        WindowFrameBound::Following(expr) => format!("{} FOLLOWING", render_expr(expr)),
        WindowFrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".to_owned(),
    }
}

fn render_sort_key(key: &crate::query::SortGroupClause) -> String {
    let mut text = render_expr(&key.expr);
    if !key.ascending {
        text.push_str(" DESC");
    }
    let default_nulls_first = !key.ascending;
    if key.nulls_first != default_nulls_first {
        text.push_str(if key.nulls_first {
            " NULLS FIRST"
        } else {
            " NULLS LAST"
        });
    }
    text
}

/// Renders one expression in PostgreSQL's `EXPLAIN` notation.
#[must_use]
pub fn render_expr(expr: &Expr) -> String {
    match expr {
        Expr::Var(var) => format!("{}.{}", var.relation, var.name),
        Expr::Const(constant) => render_const(constant),
        Expr::Param(param) => format!("${}", param.number),
        Expr::Op {
            op, left, right, ..
        } => format!(
            "({} {} {})",
            render_expr(left),
            op.symbol(),
            render_expr(right)
        ),
        Expr::Unary { op, expr, .. } => match op {
            UnaryKind::Not => format!("(NOT {})", render_expr(expr)),
            UnaryKind::Plus | UnaryKind::Minus => {
                format!("({}{})", op.symbol(), render_expr(expr))
            }
        },
        Expr::Bool { op, args } => format!(
            "({})",
            args.iter()
                .map(render_expr)
                .collect::<Vec<_>>()
                .join(&format!(" {} ", op.keyword()))
        ),
        Expr::Not(inner) => format!("(NOT {})", render_expr(inner)),
        Expr::IsNull { expr, negated } => format!(
            "({} IS {}NULL)",
            render_expr(expr),
            if *negated { "NOT " } else { "" }
        ),
        Expr::IsBool {
            expr,
            value,
            negated,
        } => format!(
            "({} IS {}{})",
            render_expr(expr),
            if *negated { "NOT " } else { "" },
            match value {
                Some(true) => "TRUE",
                Some(false) => "FALSE",
                None => "UNKNOWN",
            }
        ),
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => format!(
            "({} IS {}DISTINCT FROM {})",
            render_expr(left),
            if *negated { "NOT " } else { "" },
            render_expr(right)
        ),
        Expr::Between {
            expr,
            low,
            high,
            negated,
            symmetric,
        } => format!(
            "({} {}BETWEEN {}{} AND {})",
            render_expr(expr),
            if *negated { "NOT " } else { "" },
            if *symmetric { "SYMMETRIC " } else { "" },
            render_expr(low),
            render_expr(high)
        ),
        Expr::InList {
            expr,
            list,
            negated,
        } => format!(
            "({} {}IN ({}))",
            render_expr(expr),
            if *negated { "NOT " } else { "" },
            list.iter().map(render_expr).collect::<Vec<_>>().join(", ")
        ),
        Expr::Subscript {
            expr,
            lower,
            upper,
            is_slice,
            ..
        } => {
            let lower = lower.as_deref().map(render_expr).unwrap_or_default();
            let upper = upper.as_deref().map(render_expr).unwrap_or_default();
            if *is_slice {
                format!("({}[{}:{}])", render_expr(expr), lower, upper)
            } else {
                format!("({}[{}])", render_expr(expr), lower)
            }
        }
        Expr::Like {
            expr,
            pattern,
            case_insensitive,
            similar,
            negated,
            ..
        } => {
            let operator = match (case_insensitive, negated) {
                _ if *similar => {
                    if *negated {
                        "!~"
                    } else {
                        "~"
                    }
                }
                (false, false) => "~~",
                (false, true) => "!~~",
                (true, false) => "~~*",
                (true, true) => "!~~*",
            };
            format!(
                "({} {} {})",
                render_expr(expr),
                operator,
                render_expr(pattern)
            )
        }
        Expr::Cast {
            expr,
            target_type,
            ..
        } => {
            format!("({})::{}", render_expr(expr), type_name(*target_type))
        }
        Expr::Func { name, args, .. } => format!(
            "{}({})",
            name,
            args.iter().map(render_expr).collect::<Vec<_>>().join(", ")
        ),
        Expr::Aggregate(aggregate) => {
            let mut text = aggregate.name.clone();
            text.push('(');
            if aggregate.distinct {
                text.push_str("DISTINCT ");
            }
            if aggregate.star {
                text.push('*');
            } else {
                text.push_str(
                    &aggregate
                        .args
                        .iter()
                        .map(render_expr)
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
            text.push(')');
            if let Some(filter) = &aggregate.filter {
                let _ = write!(text, " FILTER (WHERE {})", render_expr(filter));
            }
            text
        }
        Expr::Case {
            operand,
            whens,
            else_result,
            ..
        } => {
            let mut text = String::from("CASE");
            if let Some(operand) = operand {
                text.push(' ');
                text.push_str(&render_expr(operand));
            }
            for (when, then) in whens {
                let _ = write!(
                    text,
                    " WHEN {} THEN {}",
                    render_expr(when),
                    render_expr(then)
                );
            }
            if let Some(else_result) = else_result {
                let _ = write!(text, " ELSE {}", render_expr(else_result));
            }
            text.push_str(" END");
            text
        }
        Expr::Coalesce { args, .. } => format!(
            "COALESCE({})",
            args.iter().map(render_expr).collect::<Vec<_>>().join(", ")
        ),
        Expr::NullIf { left, right, .. } => {
            format!("NULLIF({}, {})", render_expr(left), render_expr(right))
        }
        Expr::Greatest { args, .. } => format!(
            "GREATEST({})",
            args.iter().map(render_expr).collect::<Vec<_>>().join(", ")
        ),
        Expr::Least { args, .. } => format!(
            "LEAST({})",
            args.iter().map(render_expr).collect::<Vec<_>>().join(", ")
        ),
        Expr::Row(items) => format!(
            "ROW({})",
            items.iter().map(render_expr).collect::<Vec<_>>().join(", ")
        ),
        Expr::Composite { fields, .. } => format!(
            "ROW({})",
            fields
                .iter()
                .map(render_expr)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Expr::FieldAccess { expr, field, .. } => format!("({}).{}", render_expr(expr), field),
        Expr::Array { elements, .. } => format!(
            "ARRAY[{}]",
            elements
                .iter()
                .map(render_expr)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Expr::ScalarSubquery(_) => "(SubPlan)".to_owned(),
        Expr::ArraySubquery(_) => "ARRAY(SubPlan)".to_owned(),
        Expr::Exists(_) => "(SubPlan)".to_owned(),
        Expr::InSubquery { expr, negated, .. } => format!(
            "({} {} (SubPlan))",
            render_expr(expr),
            if *negated { "NOT IN" } else { "IN" }
        ),
        Expr::AnyAllSubquery {
            op,
            quantifier,
            left,
            ..
        } => format!(
            "({} {} {} (SubPlan))",
            render_expr(left),
            op.symbol(),
            quantifier.as_str()
        ),
        Expr::AnyAllArray {
            op,
            quantifier,
            left,
            array,
            ..
        } => format!(
            "({} {} {} ({}))",
            render_expr(left),
            op.symbol(),
            quantifier.as_str(),
            render_expr(array)
        ),
        Expr::WindowFunc(window) => {
            let mut text = format!(
                "{}({})",
                window.name,
                if window.star {
                    "*".to_owned()
                } else {
                    window
                        .args
                        .iter()
                        .map(render_expr)
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            );
            text.push_str(" OVER (");
            let mut parts = Vec::new();
            if !window.partition_by.is_empty() {
                parts.push(format!(
                    "PARTITION BY {}",
                    window
                        .partition_by
                        .iter()
                        .map(render_expr)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if !window.order_by.is_empty() {
                parts.push(format!(
                    "ORDER BY {}",
                    window
                        .order_by
                        .iter()
                        .map(render_sort_key)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            parts.push(render_window_frame(&window.frame));
            text.push_str(&parts.join(" "));
            text.push(')');
            text
        }
        Expr::Grouping { args, .. } => format!(
            "GROUPING({})",
            args.iter().map(render_expr).collect::<Vec<_>>().join(", ")
        ),
        Expr::JsonFunction {
            kind,
            context,
            path,
            ..
        } => format!(
            "{}({}, {})",
            kind.sql_name().to_uppercase(),
            render_expr(context),
            render_expr(path)
        ),
        Expr::Default => "DEFAULT".to_owned(),
    }
}

/// Actual execution statistics included by JSON `EXPLAIN ANALYZE`.
#[derive(Debug, Clone, Copy)]
pub struct ExplainActuals {
    /// Number of rows produced by the statement.
    pub actual_rows: usize,
    /// Execution time in milliseconds.
    pub execution_ms: f64,
    /// Planning time in milliseconds.
    pub planning_ms: f64,
}

/// Renders a plan as PostgreSQL `EXPLAIN (FORMAT JSON)` output.
#[must_use]
pub fn explain_json(plan: &Plan) -> String {
    explain_json_with_options(plan, false, None)
}

/// Renders a plan as PostgreSQL `EXPLAIN (FORMAT JSON)` output, optionally
/// including verbose output and `ANALYZE` statistics.
#[must_use]
pub fn explain_json_with_options(
    plan: &Plan,
    verbose: bool,
    actuals: Option<ExplainActuals>,
) -> String {
    let mut out = String::from("[\n  {\n    \"Plan\": ");
    render_json_node(plan, verbose, actuals, None, 4, &mut out);
    if let Some(actual) = actuals {
        let _ = write!(
            out,
            ",\n    \"Planning Time\": {:.3},\n    \"Execution Time\": {:.3}",
            actual.planning_ms, actual.execution_ms
        );
    }
    out.push_str("\n  }\n]");
    out
}

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character if (character as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", character as u32);
            }
            character => out.push(character),
        }
    }
    out.push('"');
    out
}

fn render_json_node(
    plan: &Plan,
    verbose: bool,
    actuals: Option<ExplainActuals>,
    parent_relationship: Option<&str>,
    indent: usize,
    out: &mut String,
) {
    let pad = " ".repeat(indent + 2);
    let mut fields: Vec<(String, String)> = Vec::new();
    if let Some(relationship) = parent_relationship {
        fields.push((
            "Parent Relationship".to_owned(),
            json_string(relationship),
        ));
    }
    fields.push(("Node Type".to_owned(), json_string(plan.node_name())));
    match plan {
        Plan::SeqScan(node) => {
            fields.push(("Relation Name".to_owned(), json_string(&node.relation_name)));
            fields.push(("Alias".to_owned(), json_string(&node.alias)));
            if node.parallel_aware {
                fields.push(("Parallel Aware".to_owned(), "true".to_owned()));
            }
        }
        Plan::IndexScan(node) => {
            fields.push(("Relation Name".to_owned(), json_string(&node.relation_name)));
            fields.push(("Alias".to_owned(), json_string(&node.alias)));
            fields.push(("Index Name".to_owned(), json_string(&node.index_name)));
        }
        Plan::IndexOnlyScan(node) => {
            fields.push(("Relation Name".to_owned(), json_string(&node.relation_name)));
            fields.push(("Alias".to_owned(), json_string(&node.alias)));
            fields.push(("Index Name".to_owned(), json_string(&node.index_name)));
        }
        Plan::BitmapIndexScan(node) => {
            fields.push(("Index Name".to_owned(), json_string(&node.index_name)));
        }
        Plan::BitmapHeapScan(node) => {
            fields.push(("Relation Name".to_owned(), json_string(&node.relation_name)));
            fields.push(("Alias".to_owned(), json_string(&node.alias)));
        }
        Plan::SubqueryScan(node) => {
            fields.push(("Alias".to_owned(), json_string(&node.alias)));
        }
        Plan::CteScan(node) => {
            fields.push(("CTE Name".to_owned(), json_string(&node.name)));
        }
        Plan::WorkTableScan(node) => {
            fields.push(("CTE Name".to_owned(), json_string(&node.name)));
        }
        Plan::FunctionScan(node) => {
            fields.push(("Function Name".to_owned(), json_string(&node.alias)));
        }
        Plan::Insert(node) => {
            fields.push(("Operation".to_owned(), json_string("Insert")));
            fields.push(("Relation Name".to_owned(), json_string(&node.relation_name)));
        }
        Plan::Update(node) => {
            fields.push(("Operation".to_owned(), json_string("Update")));
            fields.push(("Relation Name".to_owned(), json_string(&node.relation_name)));
        }
        Plan::Delete(node) => {
            fields.push(("Operation".to_owned(), json_string("Delete")));
            fields.push(("Relation Name".to_owned(), json_string(&node.relation_name)));
        }
        Plan::Merge(node) => {
            fields.push(("Operation".to_owned(), json_string("Merge")));
            fields.push(("Relation Name".to_owned(), json_string(&node.relation_name)));
        }
        _ => {}
    }
    fields.push((
        "Startup Cost".to_owned(),
        format!("{:.2}", plan.startup_cost()),
    ));
    fields.push((
        "Total Cost".to_owned(),
        format!("{:.2}", plan.total_cost()),
    ));
    fields.push(("Plan Rows".to_owned(), format_rows(plan.rows())));
    fields.push(("Plan Width".to_owned(), plan.width().to_string()));
    if verbose {
        let output = plan
            .schema()
            .iter()
            .map(|column| column.name.clone())
            .collect::<Vec<_>>()
            .join(", ");
        if !output.is_empty() {
            fields.push(("Output".to_owned(), json_string(&output)));
        }
    }
    for detail in node_details(plan) {
        if let Some((key, value)) = detail.split_once(": ") {
            fields.push((key.to_owned(), json_string(value)));
        } else {
            fields.push((detail, "true".to_owned()));
        }
    }
    if let Some(actual) = actuals {
        fields.push(("Actual Rows".to_owned(), actual.actual_rows.to_string()));
        fields.push(("Actual Loops".to_owned(), "1".to_owned()));
        fields.push(("Actual Time".to_owned(), format!("{:.3}", actual.execution_ms)));
        fields.push(("Actual Startup Time".to_owned(), format!("{:.3}", actual.execution_ms)));
        fields.push(("Actual Total Time".to_owned(), format!("{:.3}", actual.execution_ms)));
    }

    out.push_str("{\n");
    for (index, (key, value)) in fields.iter().enumerate() {
        if index > 0 {
            out.push_str(",\n");
        }
        let _ = write!(out, "{pad}{}: {value}", json_string(key));
    }
    let children = plan.children();
    if !children.is_empty() {
        if !fields.is_empty() {
            out.push_str(",\n");
        }
        let _ = write!(out, "{pad}\"Plans\": [\n");
        for (index, child) in children.iter().enumerate() {
            if index > 0 {
                out.push_str(",\n");
            }
            let relationship = match plan {
                Plan::HashJoin(_) | Plan::MergeJoin(_) | Plan::NestedLoopJoin(_) => {
                    if index == 0 {
                        "Outer"
                    } else {
                        "Inner"
                    }
                }
                Plan::SetOp(_) | Plan::Append(_) => "Member",
                Plan::InitPlan(_) => "InitPlan",
                Plan::SubPlan(_) => "SubPlan",
                _ => "Outer",
            };
            out.push_str(&" ".repeat(indent + 4));
            render_json_node(
                child,
                verbose,
                None,
                Some(relationship),
                indent + 4,
                out,
            );
        }
        let _ = write!(out, "\n{pad}]");
    }
    let _ = write!(out, "\n{}}}", " ".repeat(indent));
}

fn render_const(constant: &crate::query::Const) -> String {
    use crate::query::ConstValue;
    match &constant.value {
        ConstValue::String(value) => {
            let escaped = value.replace('\'', "''");
            if constant.const_type == OID_UNKNOWN {
                format!("'{escaped}'::text")
            } else {
                format!("'{escaped}'::{}", type_name(constant.const_type))
            }
        }
        ConstValue::Number(value) => value.clone(),
        ConstValue::Boolean(value) => value.to_string(),
        ConstValue::Null => "NULL".to_owned(),
    }
}

/// Renders a target list as a comma-separated expression list.
#[must_use]
pub fn render_target_list(targets: &[crate::query::TargetEntry]) -> String {
    targets
        .iter()
        .map(|entry| render_expr(&entry.expr))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Renders a schema as `name type, ...` (used by tests and debugging).
#[must_use]
pub fn render_schema(schema: &[PlanColumn]) -> String {
    schema
        .iter()
        .map(|column| format!("{} {}", column.name, type_name(column.type_oid)))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::{format_rows, render_expr};
    use crate::query::{Const, ConstValue, Expr, OpKind, Var};
    use rusty_types::oid::{OID_INT4, OID_TEXT};

    #[test]
    fn rows_are_rounded_with_a_minimum_of_one() {
        assert_eq!(format_rows(0.0), "0");
        assert_eq!(format_rows(0.2), "1");
        assert_eq!(format_rows(2549.9), "2550");
    }

    #[test]
    fn expressions_render_postgres_style() {
        let var = Expr::Var(Var {
            varno: 1,
            varattno: 1,
            relation: "t".to_owned(),
            name: "a".to_owned(),
            var_type: OID_INT4,
            varlevelsup: 0,
        });
        let constant = Expr::Const(Const {
            value: ConstValue::Number("10".to_owned()),
            const_type: OID_INT4,
        });
        let comparison = Expr::Op {
            op: OpKind::Gt,
            left: Box::new(var.clone()),
            right: Box::new(constant),
            result_type: 16,
        };
        assert_eq!(render_expr(&comparison), "(t.a > 10)");
        let text = Expr::Const(Const {
            value: ConstValue::String("it's".to_owned()),
            const_type: OID_TEXT,
        });
        assert_eq!(render_expr(&text), "'it''s'::text");
    }
}
