//! Conservative column pruning before row-materializing joins.

use std::collections::{BTreeMap, BTreeSet};

use rusty_planner::plan::{Plan, PlanColumn, Project, SeqScan};
use rusty_planner::query::{Expr, JoinType, TargetEntry, Var};
use rusty_types::oid::{
    OID_BOOL, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4,
    OID_INT8, OID_NAME, OID_NUMERIC, OID_TEXT, OID_VARCHAR,
};

/// Returns a narrower execution plan when all dependencies are understood.
///
/// The scans themselves remain unchanged: projection happens only after a
/// provider has produced a complete batch, preserving its visibility,
/// security and decoding behavior.
pub(crate) fn prune(plan: &Plan, supports_scan: impl Fn(&SeqScan) -> bool) -> Option<Plan> {
    if !matches!(plan, Plan::Project(_) | Plan::HashAggregate(_)) || !has_candidate(plan) {
        return None;
    }
    let mut scans = BTreeMap::new();
    let mut needed = BTreeSet::new();
    inspect(plan, &mut scans, &mut needed, &supports_scan)?;
    for &(rte, attnum) in &needed {
        if attnum <= 0 || usize::try_from(attnum).ok()? > *scans.get(&rte)? {
            return None;
        }
    }
    let mut changed = false;
    let result = rewrite(plan.clone(), &needed, &mut changed)?;
    changed.then_some(result)
}

fn has_candidate(plan: &Plan) -> bool {
    match plan {
        Plan::SeqScan(_) => true,
        Plan::Project(node) => {
            !matches!(&*node.input, Plan::SeqScan(_)) && has_candidate(&node.input)
        }
        Plan::HashAggregate(node) => {
            !matches!(&*node.input, Plan::SeqScan(_)) && has_candidate(&node.input)
        }
        Plan::Filter(node) => has_candidate(&node.input),
        Plan::HashJoin(node) => has_candidate(&node.build) || has_candidate(&node.probe),
        _ => false,
    }
}

fn inspect(
    plan: &Plan,
    scans: &mut BTreeMap<usize, usize>,
    needed: &mut BTreeSet<(usize, i16)>,
    supports_scan: &impl Fn(&SeqScan) -> bool,
) -> Option<()> {
    match plan {
        Plan::SeqScan(scan) => {
            if scans.insert(scan.rte_index, scan.schema.len()).is_some()
                || scan.schema.len() > i16::MAX as usize
                || !scan.schema.iter().all(|column| roundtrips(column.type_oid))
                || !supports_scan(scan)
            {
                return None;
            }
            if let Some(filter) = &scan.filter {
                dependencies(filter, needed)?;
            }
        }
        Plan::Project(project) => {
            for target in &project.target_list {
                dependencies(&target.expr, needed)?;
            }
            inspect(&project.input, scans, needed, supports_scan)?;
        }
        Plan::Filter(filter) => {
            dependencies(&filter.predicate, needed)?;
            inspect(&filter.input, scans, needed, supports_scan)?;
        }
        Plan::HashAggregate(aggregate) => {
            for expr in aggregate.group_by.iter().chain(&aggregate.aggregates) {
                dependencies(expr, needed)?;
            }
            inspect(&aggregate.input, scans, needed, supports_scan)?;
        }
        Plan::HashJoin(join) if join.join_type == JoinType::Inner => {
            for (probe, build) in &join.hash_condition {
                dependencies(probe, needed)?;
                dependencies(build, needed)?;
            }
            if let Some(filter) = &join.join_filter {
                dependencies(filter, needed)?;
            }
            inspect(&join.build, scans, needed, supports_scan)?;
            inspect(&join.probe, scans, needed, supports_scan)?;
        }
        _ => return None,
    }
    Some(())
}

fn dependencies(expr: &Expr, needed: &mut BTreeSet<(usize, i16)>) -> Option<()> {
    let mut subqueries = Vec::new();
    expr.collect_subqueries(&mut subqueries);
    if !subqueries.is_empty() {
        return None;
    }
    let mut vars = Vec::new();
    expr.collect_vars(&mut vars);
    for var in vars {
        if var.varlevelsup != 0 {
            return None;
        }
        needed.insert((var.varno, var.varattno));
    }
    Some(())
}

// A scan's full batch is converted before projection. These representations
// also round-trip through the join's row-to-vector conversion without errors.
fn roundtrips(oid: u32) -> bool {
    matches!(
        oid,
        OID_BOOL
            | OID_INT2
            | OID_INT4
            | OID_INT8
            | OID_FLOAT4
            | OID_FLOAT8
            | OID_NUMERIC
            | OID_TEXT
            | OID_VARCHAR
            | OID_BPCHAR
            | OID_NAME
            | OID_CHAR
            | OID_BYTEA
    )
}

fn rewrite(plan: Plan, needed: &BTreeSet<(usize, i16)>, changed: &mut bool) -> Option<Plan> {
    match plan {
        Plan::SeqScan(scan) => Some(project_scan(scan, needed, changed)),
        Plan::Project(mut node) => {
            if !matches!(&*node.input, Plan::SeqScan(_)) {
                node.input = Box::new(rewrite(*node.input, needed, changed)?);
            }
            Some(Plan::Project(node))
        }
        Plan::Filter(mut node) => {
            node.input = Box::new(rewrite(*node.input, needed, changed)?);
            node.schema = node.input.schema().to_vec();
            Some(Plan::Filter(node))
        }
        Plan::HashAggregate(mut node) => {
            // Aggregates already read only their argument columns, and the
            // scalar case may use the provider's direct aggregate path.
            if !matches!(&*node.input, Plan::SeqScan(_)) {
                node.input = Box::new(rewrite(*node.input, needed, changed)?);
            }
            Some(Plan::HashAggregate(node))
        }
        Plan::HashJoin(mut node) => {
            let build_first =
                if matches_schema(node.build.schema(), node.probe.schema(), &node.schema) {
                    true
                } else if matches_schema(node.probe.schema(), node.build.schema(), &node.schema) {
                    false
                } else {
                    return None;
                };
            node.build = Box::new(rewrite(*node.build, needed, changed)?);
            node.probe = Box::new(rewrite(*node.probe, needed, changed)?);
            let (first, second) = if build_first {
                (node.build.schema(), node.probe.schema())
            } else {
                (node.probe.schema(), node.build.schema())
            };
            node.schema = first.iter().chain(second).cloned().collect();
            // The executor currently infers join order from names and types.
            // Do not change an order that would become ambiguous.
            if !build_first
                && matches_schema(node.build.schema(), node.probe.schema(), &node.schema)
            {
                return None;
            }
            Some(Plan::HashJoin(node))
        }
        _ => None,
    }
}

fn project_scan(scan: SeqScan, needed: &BTreeSet<(usize, i16)>, changed: &mut bool) -> Plan {
    let columns: Vec<_> = scan
        .schema
        .iter()
        .enumerate()
        .filter_map(|(index, column)| {
            let attnum = i16::try_from(index + 1).ok()?;
            needed
                .contains(&(scan.rte_index, attnum))
                .then_some((attnum, column.clone()))
        })
        .collect();
    if columns.len() == scan.schema.len() {
        return Plan::SeqScan(scan);
    }
    *changed = true;
    let schema = columns.iter().map(|(_, column)| column.clone()).collect();
    let target_list = columns
        .into_iter()
        .enumerate()
        .map(|(index, (attnum, column))| TargetEntry {
            resno: index + 1,
            name: column.name.clone(),
            expr: Expr::Var(Var {
                varno: scan.rte_index,
                varattno: attnum,
                relation: scan.alias.clone(),
                name: column.name,
                var_type: column.type_oid,
                varlevelsup: 0,
            }),
        })
        .collect();
    let stats = scan.stats;
    Plan::Project(Project {
        input: Box::new(Plan::SeqScan(scan)),
        target_list,
        schema,
        stats,
    })
}

fn matches_schema(first: &[PlanColumn], second: &[PlanColumn], expected: &[PlanColumn]) -> bool {
    first.len() + second.len() == expected.len() && first.iter().chain(second).eq(expected.iter())
}

#[cfg(test)]
mod tests {
    use rusty_catalog::Oid;
    use rusty_planner::cost::Cost;
    use rusty_planner::plan::{HashJoin, NodeStats};
    use rusty_types::oid::OID_INT4;

    use super::*;

    fn scan(rte_index: usize, payload: &str) -> Plan {
        Plan::SeqScan(SeqScan {
            rte_index,
            alias: format!("r{rte_index}"),
            relation_name: "t".into(),
            relation_oid: Oid::new(rte_index as u32),
            filter: None,
            parallel_aware: false,
            schema: vec![
                PlanColumn::new("id", OID_INT4),
                PlanColumn::new(payload, OID_TEXT),
            ],
            stats: NodeStats::new(Cost::new(0.0, 1.0), 1.0, 8),
        })
    }

    fn var(rte: usize) -> Expr {
        Expr::Var(Var {
            varno: rte,
            varattno: 1,
            relation: format!("r{rte}"),
            name: "id".into(),
            var_type: OID_INT4,
            varlevelsup: 0,
        })
    }

    #[test]
    fn ambiguous_narrowed_join_order_keeps_original_plan() {
        let build = scan(2, "build_payload");
        let probe = scan(1, "probe_payload");
        let schema = probe
            .schema()
            .iter()
            .chain(build.schema())
            .cloned()
            .collect();
        let stats = NodeStats::new(Cost::new(0.0, 1.0), 1.0, 8);
        let join = Plan::HashJoin(HashJoin {
            build: Box::new(build),
            probe: Box::new(probe),
            join_type: JoinType::Inner,
            hash_condition: vec![(var(1), var(2))],
            join_filter: None,
            null_aware: false,
            parallel_aware: false,
            schema,
            stats,
        });
        let plan = Plan::Project(Project {
            input: Box::new(join),
            target_list: vec![TargetEntry {
                resno: 1,
                name: "id".into(),
                expr: var(1),
            }],
            schema: vec![PlanColumn::new("id", OID_INT4)],
            stats,
        });
        assert!(prune(&plan, |_| true).is_none());
    }
}
