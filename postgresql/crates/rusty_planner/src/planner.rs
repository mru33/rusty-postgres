//! Plan construction: access paths, join ordering, aggregation, sorting and
//! limits.
//!
//! The planner works in three steps:
//!
//! 1. **Scans.** Each range-table entry becomes a [`SeqScan`] whose cost comes
//!    from [`RelationStats::placeholder`]. `WHERE` conjuncts that reference a
//!    single relation are pushed into the scan (only when the query has no
//!    outer join, where pushing would change semantics).
//! 2. **Joins.** For queries with only inner/cross joins the remaining
//!    predicates are assigned by join-order search: exhaustive dynamic
//!    programming over subsets for up to four relations, greedy selection
//!    above that. A join with at least one cross-side equality becomes a
//!    [`HashJoin`] with the smaller side as the hash build input; otherwise a
//!    [`NestedLoopJoin`]. Outer joins keep their syntactic order.
//! 3. **Post-processing.** Aggregation (`GROUP BY`/aggregates/`DISTINCT`),
//!    `HAVING`, projection, sorting and `LIMIT`/`OFFSET` are stacked on top.

use std::collections::{BTreeMap, BTreeSet};

use rusty_catalog::Catalog;

use crate::cost::{Cost, CostModel, RelationStats, estimate_groups, join_selectivity, selectivity};
use crate::error::PlannerError;
use crate::plan::{
    DeletePlan, Filter, HashAggregate, HashJoin, InsertPlan, Limit, NestedLoopJoin, NodeStats,
    Plan, PlanColumn, Project, ResultPlan, SeqScan, Sort, UpdatePlan, ValuesPlan, concat_schema,
    schema_width,
};
use crate::query::{
    Assignment, DeleteQuery, Expr, InsertQuery, InsertSource, JoinTree, JoinType, Query,
    RangeTblEntry, SelectQuery, TargetEntry, UpdateQuery,
};

/// A planner bound to one catalog and cost model.
#[derive(Debug, Clone, Copy)]
pub struct Planner<'a> {
    catalog: &'a Catalog,
    model: CostModel,
}

impl<'a> Planner<'a> {
    /// Creates a planner with the default cost model.
    #[must_use]
    pub fn new(catalog: &'a Catalog) -> Self {
        Self {
            catalog,
            model: CostModel::new(),
        }
    }

    /// Creates a planner with an explicit cost model.
    #[must_use]
    pub fn with_cost_model(catalog: &'a Catalog, model: CostModel) -> Self {
        Self { catalog, model }
    }

    /// Returns the cost model in use.
    #[must_use]
    pub const fn cost_model(&self) -> &CostModel {
        &self.model
    }

    /// Plans one analyzed query.
    ///
    /// # Errors
    ///
    /// Returns a [`PlannerError`] when a relation referenced by the query is
    /// not in the catalog or the query shape is not supported.
    pub fn plan(&self, query: &Query) -> Result<Plan, PlannerError> {
        match query {
            Query::Select(query) => self.plan_select(query),
            Query::Insert(query) => self.plan_insert(query),
            Query::Update(query) => self.plan_update(query),
            Query::Delete(query) => self.plan_delete(query),
        }
    }

    // -----------------------------------------------------------------------
    // SELECT
    // -----------------------------------------------------------------------

    fn plan_select(&self, query: &SelectQuery) -> Result<Plan, PlannerError> {
        let mut plan = self.plan_from_where(&query.rtable, &query.jointree, &query.where_clause);

        plan = self.plan_aggregation(plan, query);

        if query.distinct {
            plan = self.plan_distinct(plan, &query.target_list);
        }

        plan = self.plan_project(plan, &query.target_list);

        if !query.sort_clause.is_empty() {
            plan = self.plan_sort(plan, &query.sort_clause);
        }

        if query.limit.is_some() || query.offset.is_some() {
            plan = self.plan_limit(plan, query.limit, query.offset.unwrap_or(0));
        }

        Ok(plan)
    }

    /// Builds the scan/join/filter part shared by `SELECT`, `UPDATE` and
    /// `DELETE`.
    fn plan_from_where(
        &self,
        rtable: &[RangeTblEntry],
        jointree: &JoinTree,
        where_clause: &Option<Expr>,
    ) -> Plan {
        let parts = self.classify(rtable, jointree, where_clause);
        let scans = self.build_scans(rtable, &parts.scan_filters);

        if rtable.is_empty() {
            let filter = combine_conjuncts(parts.top_filters);
            let rows = filter.as_ref().map_or(1.0, selectivity);
            return Plan::Result(ResultPlan {
                one_row: true,
                filter,
                target_list: Vec::new(),
                schema: Vec::new(),
                stats: NodeStats::new(Cost::new(0.0, self.model.cpu_tuple_cost * rows), rows, 0),
            });
        }

        if parts.has_outer {
            let base = self.plan_direct_tree(jointree, &scans);
            return apply_filters(base, parts.top_filters, &self.model);
        }

        let base = self.plan_inner_joins(&scans, &parts.join_predicates);
        apply_filters(base, parts.top_filters, &self.model)
    }

    fn classify(
        &self,
        rtable: &[RangeTblEntry],
        jointree: &JoinTree,
        where_clause: &Option<Expr>,
    ) -> WhereParts {
        let has_outer = has_outer_join(jointree);
        let mut parts = WhereParts {
            scan_filters: BTreeMap::new(),
            join_predicates: Vec::new(),
            top_filters: Vec::new(),
            has_outer,
        };

        if let Some(where_clause) = where_clause {
            for conjunct in split_conjuncts(where_clause.clone()) {
                let refs = conjunct.referenced_rtes();
                if refs.is_empty() {
                    parts.top_filters.push(conjunct);
                } else if has_outer {
                    // WHERE runs after outer joins; pushing it below one
                    // would change which rows are preserved.
                    parts.top_filters.push(conjunct);
                } else if refs.len() == 1 {
                    parts
                        .scan_filters
                        .entry(refs[0])
                        .or_default()
                        .push(conjunct);
                } else {
                    parts.join_predicates.push(JoinPredicate {
                        rels: refs.into_iter().collect(),
                        expr: conjunct,
                    });
                }
            }
        }

        if !has_outer {
            collect_inner_quals(jointree, &mut |qual| {
                let refs = qual.referenced_rtes();
                if refs.len() == 1 {
                    parts.scan_filters.entry(refs[0]).or_default().push(qual);
                } else {
                    parts.join_predicates.push(JoinPredicate {
                        rels: refs.into_iter().collect(),
                        expr: qual,
                    });
                }
            });
        }

        // Keep only filters that name a real range-table entry.
        parts
            .scan_filters
            .retain(|index, _| rtable.iter().any(|rte| rte.rte_index == *index));
        parts
    }

    fn build_scans(
        &self,
        rtable: &[RangeTblEntry],
        scan_filters: &BTreeMap<usize, Vec<Expr>>,
    ) -> BTreeMap<usize, Plan> {
        let mut scans = BTreeMap::new();
        for rte in rtable {
            let filter = scan_filters
                .get(&rte.rte_index)
                .and_then(|filters| combine_conjuncts(filters.clone()));
            let relation_stats = self.relation_stats(rte);
            let select = filter.as_ref().map_or(1.0, selectivity);
            let cost = self.model.seq_scan(relation_stats, select);
            let rows = relation_stats.tuples * select;
            let schema: Vec<PlanColumn> = rte
                .columns
                .iter()
                .map(|column| PlanColumn::new(&column.name, column.type_oid))
                .collect();
            let plan = Plan::SeqScan(SeqScan {
                rte_index: rte.rte_index,
                alias: rte.alias.clone(),
                relation_name: rte.relation_name.clone(),
                relation_oid: rte.relation_oid,
                filter,
                schema,
                stats: NodeStats::new(cost, rows, relation_stats.width),
            });
            scans.insert(rte.rte_index, plan);
        }
        scans
    }

    fn relation_stats(&self, rte: &RangeTblEntry) -> RelationStats {
        match self.catalog.relation_by_oid(rte.relation_oid) {
            Ok(relation) => RelationStats::placeholder(relation),
            Err(_) => RelationStats::new(
                crate::cost::DEFAULT_TABLE_PAGES,
                crate::cost::DEFAULT_TABLE_TUPLES,
                crate::cost::DEFAULT_TUPLE_WIDTH,
            ),
        }
    }

    /// Builds the join tree for a query whose joins are all inner or cross.
    fn plan_inner_joins(
        &self,
        scans: &BTreeMap<usize, Plan>,
        predicates: &[JoinPredicate],
    ) -> Plan {
        let relations: Vec<Relation> = scans
            .iter()
            .map(|(index, plan)| Relation {
                rte_index: *index,
                plan: plan.clone(),
            })
            .collect();
        if relations.is_empty() {
            return Plan::Result(ResultPlan {
                one_row: true,
                filter: None,
                target_list: Vec::new(),
                schema: Vec::new(),
                stats: NodeStats::new(Cost::new(0.0, 0.0), 1.0, 0),
            });
        }
        if relations.len() == 1 {
            return relations[0].plan.clone();
        }
        let tree = if relations.len() <= 4 {
            self.dynamic_programming_join(&relations, predicates)
        } else {
            self.greedy_join(&relations, predicates)
        };
        self.build_join_plan(&tree, scans, predicates)
    }

    fn dynamic_programming_join(
        &self,
        relations: &[Relation],
        predicates: &[JoinPredicate],
    ) -> JoinTreePlan {
        let count = relations.len();
        let full = (1usize << count) - 1;
        let mut best: Vec<Option<DpEntry>> = vec![None; 1 << count];
        for (index, relation) in relations.iter().enumerate() {
            best[1 << index] = Some(DpEntry {
                cost: relation.plan.cost(),
                rows: relation.plan.rows(),
                tree: JoinTreePlan::Leaf(relation.rte_index),
            });
        }

        for subset in 1..=full {
            if subset.count_ones() < 2 {
                continue;
            }
            let lowest = subset & subset.wrapping_neg();
            let mut left_mask = (subset - 1) & subset;
            let mut chosen: Option<DpEntry> = None;
            while left_mask > 0 {
                if left_mask & lowest != 0 {
                    let right_mask = subset ^ left_mask;
                    if right_mask != 0 {
                        if let (Some(left), Some(right)) =
                            (best[left_mask].as_ref(), best[right_mask].as_ref())
                        {
                            let left_rtes = mask_rtes(left_mask, relations);
                            let right_rtes = mask_rtes(right_mask, relations);
                            let available =
                                available_predicates(predicates, &left_rtes, &right_rtes);
                            let candidate =
                                self.join_candidate(left, right, predicates, &available);
                            if is_better(&candidate, chosen.as_ref()) {
                                chosen = Some(candidate);
                            }
                        }
                    }
                }
                left_mask = (left_mask - 1) & subset;
            }
            best[subset] = chosen;
        }

        best[full].take().map_or_else(
            || JoinTreePlan::Leaf(relations[0].rte_index),
            |entry| entry.tree,
        )
    }

    fn greedy_join(&self, relations: &[Relation], predicates: &[JoinPredicate]) -> JoinTreePlan {
        let start = relations
            .iter()
            .enumerate()
            .min_by(|(_, left), (_, right)| {
                left.plan
                    .total_cost()
                    .total_cmp(&right.plan.total_cost())
                    .then_with(|| left.rte_index.cmp(&right.rte_index))
            })
            .map_or(0, |(index, _)| index);
        let mut joined: BTreeSet<usize> = BTreeSet::new();
        joined.insert(relations[start].rte_index);
        let mut tree = JoinTreePlan::Leaf(relations[start].rte_index);
        let mut cost = relations[start].plan.cost();
        let mut rows = relations[start].plan.rows();

        while joined.len() < relations.len() {
            let mut best: Option<(usize, DpEntry)> = None;
            for relation in relations {
                if joined.contains(&relation.rte_index) {
                    continue;
                }
                let singleton: BTreeSet<usize> = [relation.rte_index].into_iter().collect();
                let available = available_predicates(predicates, &joined, &singleton);
                let left = DpEntry {
                    cost,
                    rows,
                    tree: tree.clone(),
                };
                let right = DpEntry {
                    cost: relation.plan.cost(),
                    rows: relation.plan.rows(),
                    tree: JoinTreePlan::Leaf(relation.rte_index),
                };
                let candidate = self.join_candidate(&left, &right, predicates, &available);
                if best
                    .as_ref()
                    .is_none_or(|(_, current)| is_better(&candidate, Some(current)))
                {
                    best = Some((relation.rte_index, candidate));
                }
            }
            let Some((rte_index, entry)) = best else {
                break;
            };
            joined.insert(rte_index);
            tree = entry.tree;
            cost = entry.cost;
            rows = entry.rows;
        }
        tree
    }

    fn join_candidate(
        &self,
        left: &DpEntry,
        right: &DpEntry,
        predicates: &[JoinPredicate],
        available: &[usize],
    ) -> DpEntry {
        let exprs: Vec<Expr> = available
            .iter()
            .map(|index| predicates[*index].expr.clone())
            .collect();
        let select = join_selectivity(&exprs, left.rows, right.rows);
        let mut rows = left.rows * right.rows * select;
        if left.rows > 0.0 && right.rows > 0.0 {
            rows = rows.max(1.0);
        }

        let left_rtes = left.tree.rtes();
        let right_rtes = right.tree.rtes();
        let hashable = available
            .iter()
            .any(|index| cross_equality(&predicates[*index].expr, &left_rtes, &right_rtes));
        let (cost, method) = if hashable {
            let build_left = left.rows <= right.rows;
            let (build, probe) = if build_left {
                (left, right)
            } else {
                (right, left)
            };
            let cost = self
                .model
                .hash_join(build.cost, probe.cost, build.rows, probe.rows, select);
            (cost, JoinMethod::Hash { build_left })
        } else {
            let cost = self.model.nested_loop(
                left.cost,
                right.cost,
                left.rows,
                right.rows,
                select,
                available.len(),
            );
            (cost, JoinMethod::NestedLoop)
        };

        DpEntry {
            cost,
            rows,
            tree: JoinTreePlan::Join {
                left: Box::new(left.tree.clone()),
                right: Box::new(right.tree.clone()),
                method,
                predicates: available.to_vec(),
                rows,
                cost,
            },
        }
    }

    fn build_join_plan(
        &self,
        tree: &JoinTreePlan,
        scans: &BTreeMap<usize, Plan>,
        predicates: &[JoinPredicate],
    ) -> Plan {
        match tree {
            JoinTreePlan::Leaf(index) => scans.get(index).cloned().unwrap_or_else(|| {
                Plan::Result(ResultPlan {
                    one_row: true,
                    filter: None,
                    target_list: Vec::new(),
                    schema: Vec::new(),
                    stats: NodeStats::new(Cost::new(0.0, 0.0), 1.0, 0),
                })
            }),
            JoinTreePlan::Join {
                left,
                right,
                method,
                predicates: used,
                rows,
                cost,
            } => {
                let left_plan = self.build_join_plan(left, scans, predicates);
                let right_plan = self.build_join_plan(right, scans, predicates);
                let schema = concat_schema(left_plan.schema(), right_plan.schema());
                let width = schema_width(&schema);
                let stats = NodeStats::new(*cost, *rows, width.max(1));
                let exprs: Vec<Expr> = used
                    .iter()
                    .map(|index| predicates[*index].expr.clone())
                    .collect();
                match method {
                    JoinMethod::Hash { build_left } => {
                        let probe_rtes: BTreeSet<usize> = if *build_left {
                            right.rtes()
                        } else {
                            left.rtes()
                        };
                        let mut hash_condition = Vec::new();
                        let mut join_filter = Vec::new();
                        for expr in exprs {
                            if let Some(pair) = split_hash_operand(&expr, &probe_rtes) {
                                hash_condition.push(pair);
                            } else {
                                join_filter.push(expr);
                            }
                        }
                        let (build, probe) = if *build_left {
                            (left_plan, right_plan)
                        } else {
                            (right_plan, left_plan)
                        };
                        Plan::HashJoin(HashJoin {
                            build: Box::new(build),
                            probe: Box::new(probe),
                            join_type: JoinType::Inner,
                            hash_condition,
                            join_filter: combine_conjuncts(join_filter),
                            schema,
                            stats,
                        })
                    }
                    JoinMethod::NestedLoop => Plan::NestedLoopJoin(NestedLoopJoin {
                        left: Box::new(left_plan),
                        right: Box::new(right_plan),
                        join_type: JoinType::Inner,
                        condition: combine_conjuncts(exprs),
                        schema,
                        stats,
                    }),
                }
            }
        }
    }

    /// Builds a join plan preserving the syntactic join order, used when the
    /// query contains outer joins.
    fn plan_direct_tree(&self, tree: &JoinTree, scans: &BTreeMap<usize, Plan>) -> Plan {
        match tree {
            JoinTree::Empty => Plan::Result(ResultPlan {
                one_row: true,
                filter: None,
                target_list: Vec::new(),
                schema: Vec::new(),
                stats: NodeStats::new(Cost::new(0.0, 0.0), 1.0, 0),
            }),
            JoinTree::RangeTblRef(index) => scans.get(index).cloned().unwrap_or_else(|| {
                Plan::Result(ResultPlan {
                    one_row: true,
                    filter: None,
                    target_list: Vec::new(),
                    schema: Vec::new(),
                    stats: NodeStats::new(Cost::new(0.0, 0.0), 1.0, 0),
                })
            }),
            JoinTree::Join(node) => {
                let left = self.plan_direct_tree(&node.left, scans);
                let right = self.plan_direct_tree(&node.right, scans);
                let schema = concat_schema(left.schema(), right.schema());
                let width = schema_width(&schema).max(1);
                let select = join_selectivity(&node.quals, left.rows(), right.rows());
                let mut rows = left.rows() * right.rows() * select;
                if left.rows() > 0.0 && right.rows() > 0.0 {
                    rows = rows.max(1.0);
                }
                rows = match node.join_type {
                    JoinType::Left => rows.max(left.rows()),
                    JoinType::Right => rows.max(right.rows()),
                    JoinType::Full => rows.max(left.rows().max(right.rows())),
                    JoinType::Inner | JoinType::Cross => rows,
                };
                let join_type = match node.join_type {
                    JoinType::Cross => JoinType::Inner,
                    other => other,
                };
                let condition = combine_conjuncts(node.quals.clone());
                let left_rtes = mask_of_plan(&left);
                let right_rtes = mask_of_plan(&right);
                let hashable = join_type == JoinType::Inner
                    && node
                        .quals
                        .iter()
                        .any(|qual| cross_equality(qual, &left_rtes, &right_rtes));
                if hashable {
                    let build_left = left.rows() <= right.rows();
                    let (build, probe) = if build_left {
                        (left, right)
                    } else {
                        (right, left)
                    };
                    let cost = self.model.hash_join(
                        build.cost(),
                        probe.cost(),
                        build.rows(),
                        probe.rows(),
                        select,
                    );
                    let probe_rtes = mask_of_plan(&probe);
                    let mut hash_condition = Vec::new();
                    let mut join_filter = Vec::new();
                    for expr in node.quals.clone() {
                        if let Some(pair) = split_hash_operand(&expr, &probe_rtes) {
                            hash_condition.push(pair);
                        } else {
                            join_filter.push(expr);
                        }
                    }
                    Plan::HashJoin(HashJoin {
                        build: Box::new(build),
                        probe: Box::new(probe),
                        join_type,
                        hash_condition,
                        join_filter: combine_conjuncts(join_filter),
                        schema,
                        stats: NodeStats::new(cost, rows, width),
                    })
                } else {
                    let cost = self.model.nested_loop(
                        left.cost(),
                        right.cost(),
                        left.rows(),
                        right.rows(),
                        select,
                        node.quals.len(),
                    );
                    Plan::NestedLoopJoin(NestedLoopJoin {
                        left: Box::new(left),
                        right: Box::new(right),
                        join_type,
                        condition,
                        schema,
                        stats: NodeStats::new(cost, rows, width),
                    })
                }
            }
        }
    }

    fn plan_aggregation(&self, plan: Plan, query: &SelectQuery) -> Plan {
        let mut aggregates = Vec::new();
        for entry in &query.target_list {
            entry.expr.collect_aggregates(&mut aggregates);
        }
        if let Some(having) = &query.having {
            having.collect_aggregates(&mut aggregates);
        }

        if query.group_by.is_empty() && aggregates.is_empty() {
            return match &query.having {
                Some(having) => apply_filters(plan, vec![having.clone()], &self.model),
                None => plan,
            };
        }

        let groups = if query.group_by.is_empty() {
            1.0
        } else {
            estimate_groups(plan.rows(), query.group_by.len())
        };
        let cost = self
            .model
            .hash_aggregate(plan.cost(), plan.rows(), groups, aggregates.len());
        let mut schema = Vec::with_capacity(query.group_by.len() + aggregates.len());
        for expr in &query.group_by {
            schema.push(PlanColumn::new(expr_label(expr), expr.expr_type()));
        }
        for expr in &aggregates {
            schema.push(PlanColumn::new(expr_label(expr), expr.expr_type()));
        }
        let width = schema_width(&schema).max(1);
        let plan = Plan::HashAggregate(HashAggregate {
            input: Box::new(plan),
            group_by: query.group_by.clone(),
            aggregates,
            schema,
            stats: NodeStats::new(cost, groups, width),
        });

        match &query.having {
            Some(having) => apply_filters(plan, vec![having.clone()], &self.model),
            None => plan,
        }
    }

    fn plan_distinct(&self, plan: Plan, target_list: &[TargetEntry]) -> Plan {
        let group_by: Vec<Expr> = target_list.iter().map(|entry| entry.expr.clone()).collect();
        let groups = estimate_groups(plan.rows(), group_by.len());
        let cost = self
            .model
            .hash_aggregate(plan.cost(), plan.rows(), groups, 0);
        let schema: Vec<PlanColumn> = target_list
            .iter()
            .map(|entry| PlanColumn::new(entry.name.clone(), entry.type_oid()))
            .collect();
        let width = schema_width(&schema).max(1);
        Plan::HashAggregate(HashAggregate {
            input: Box::new(plan),
            group_by,
            aggregates: Vec::new(),
            schema,
            stats: NodeStats::new(cost, groups, width),
        })
    }

    fn plan_project(&self, plan: Plan, target_list: &[TargetEntry]) -> Plan {
        let schema: Vec<PlanColumn> = target_list
            .iter()
            .map(|entry| PlanColumn::new(entry.name.clone(), entry.type_oid()))
            .collect();
        let width = schema_width(&schema).max(1);
        let rows = plan.rows();
        let cost = Cost::new(
            plan.startup_cost(),
            plan.total_cost() + rows * self.model.cpu_tuple_cost,
        );
        Plan::Project(Project {
            input: Box::new(plan),
            target_list: target_list.to_vec(),
            schema,
            stats: NodeStats::new(cost, rows, width),
        })
    }

    fn plan_sort(&self, plan: Plan, sort_keys: &[crate::query::SortGroupClause]) -> Plan {
        let rows = plan.rows();
        let width = plan.width();
        let cost = self.model.sort(plan.cost(), rows, width);
        let schema = plan.schema().to_vec();
        Plan::Sort(Sort {
            input: Box::new(plan),
            sort_keys: sort_keys.to_vec(),
            schema,
            stats: NodeStats::new(cost, rows, width),
        })
    }

    fn plan_limit(&self, plan: Plan, limit: Option<i64>, offset: i64) -> Plan {
        let input_rows = plan.rows();
        let remaining = (input_rows - offset as f64).max(0.0);
        let rows = match limit {
            Some(limit) => remaining.min(limit as f64),
            None => remaining,
        };
        let cost = self.model.limit(plan.cost(), input_rows, rows);
        let schema = plan.schema().to_vec();
        let width = plan.width();
        Plan::Limit(Limit {
            input: Box::new(plan),
            limit,
            offset,
            schema,
            stats: NodeStats::new(cost, rows, width),
        })
    }

    // -----------------------------------------------------------------------
    // INSERT / UPDATE / DELETE
    // -----------------------------------------------------------------------

    fn plan_insert(&self, query: &InsertQuery) -> Result<Plan, PlannerError> {
        let source = match &query.source {
            InsertSource::Values(rows) => {
                let schema: Vec<PlanColumn> = query
                    .columns
                    .iter()
                    .map(|column| PlanColumn::new(&column.name, column.type_oid))
                    .collect();
                let width = schema_width(&schema).max(1);
                let count = rows.len() as f64;
                Plan::Values(ValuesPlan {
                    rows: rows.clone(),
                    schema,
                    stats: NodeStats::new(
                        Cost::new(0.0, count * self.model.cpu_tuple_cost),
                        count,
                        width,
                    ),
                })
            }
            InsertSource::Select(select) => self.plan_select(select)?,
        };
        let rows = source.rows();
        let cost = self.model.modify_table(source.cost(), rows);
        let columns: Vec<PlanColumn> = query
            .columns
            .iter()
            .map(|column| PlanColumn::new(&column.name, column.type_oid))
            .collect();
        let width = schema_width(&columns).max(1);
        Ok(Plan::Insert(InsertPlan {
            relation_name: query.relation.relation_name.clone(),
            relation_oid: query.relation.relation_oid,
            columns,
            source: Box::new(source),
            returning: query.returning.clone(),
            stats: NodeStats::new(cost, rows, width),
        }))
    }

    fn plan_update(&self, query: &UpdateQuery) -> Result<Plan, PlannerError> {
        let input = self.plan_from_where(&query.rtable, &query.jointree, &query.where_clause);
        let rows = input.rows();
        let width = input.width();
        let cost = self.model.modify_table(input.cost(), rows);
        let assignments: Vec<Assignment> = query.assignments.clone();
        Ok(Plan::Update(UpdatePlan {
            relation_name: query.relation.relation_name.clone(),
            relation_oid: query.relation.relation_oid,
            assignments,
            input: Box::new(input),
            returning: query.returning.clone(),
            stats: NodeStats::new(cost, rows, width),
        }))
    }

    fn plan_delete(&self, query: &DeleteQuery) -> Result<Plan, PlannerError> {
        let input = self.plan_from_where(&query.rtable, &query.jointree, &query.where_clause);
        let rows = input.rows();
        let width = input.width();
        let cost = self.model.modify_table(input.cost(), rows);
        Ok(Plan::Delete(DeletePlan {
            relation_name: query.relation.relation_name.clone(),
            relation_oid: query.relation.relation_oid,
            input: Box::new(input),
            returning: query.returning.clone(),
            stats: NodeStats::new(cost, rows, width),
        }))
    }
}

/// Plans an analyzed query with a default [`Planner`].
///
/// # Errors
///
/// Returns a [`PlannerError`] when planning fails; see [`Planner::plan`].
pub fn plan_query(query: &Query, catalog: &Catalog) -> Result<Plan, PlannerError> {
    Planner::new(catalog).plan(query)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct WhereParts {
    scan_filters: BTreeMap<usize, Vec<Expr>>,
    join_predicates: Vec<JoinPredicate>,
    top_filters: Vec<Expr>,
    has_outer: bool,
}

struct JoinPredicate {
    rels: BTreeSet<usize>,
    expr: Expr,
}

struct Relation {
    rte_index: usize,
    plan: Plan,
}

#[derive(Clone)]
struct DpEntry {
    cost: Cost,
    rows: f64,
    tree: JoinTreePlan,
}

#[derive(Clone)]
enum JoinTreePlan {
    Leaf(usize),
    Join {
        left: Box<JoinTreePlan>,
        right: Box<JoinTreePlan>,
        method: JoinMethod,
        predicates: Vec<usize>,
        rows: f64,
        cost: Cost,
    },
}

impl JoinTreePlan {
    fn rtes(&self) -> BTreeSet<usize> {
        let mut out = BTreeSet::new();
        self.collect_rtes(&mut out);
        out
    }

    fn collect_rtes(&self, out: &mut BTreeSet<usize>) {
        match self {
            Self::Leaf(index) => {
                out.insert(*index);
            }
            Self::Join { left, right, .. } => {
                left.collect_rtes(out);
                right.collect_rtes(out);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum JoinMethod {
    Hash { build_left: bool },
    NestedLoop,
}

fn is_better(candidate: &DpEntry, current: Option<&DpEntry>) -> bool {
    match current {
        None => true,
        Some(current) => {
            let delta = candidate.cost.total - current.cost.total;
            if delta.abs() > 1e-9 {
                delta < 0.0
            } else {
                candidate.rows < current.rows - 1e-9
            }
        }
    }
}

fn mask_rtes(mask: usize, relations: &[Relation]) -> BTreeSet<usize> {
    relations
        .iter()
        .enumerate()
        .filter(|(index, _)| mask & (1 << index) != 0)
        .map(|(_, relation)| relation.rte_index)
        .collect()
}

fn available_predicates(
    predicates: &[JoinPredicate],
    left: &BTreeSet<usize>,
    right: &BTreeSet<usize>,
) -> Vec<usize> {
    predicates
        .iter()
        .enumerate()
        .filter(|(_, predicate)| {
            let all = predicate
                .rels
                .iter()
                .all(|rel| left.contains(rel) || right.contains(rel));
            let in_left = predicate.rels.iter().all(|rel| left.contains(rel));
            let in_right = predicate.rels.iter().all(|rel| right.contains(rel));
            all && !in_left && !in_right
        })
        .map(|(index, _)| index)
        .collect()
}

/// Returns `true` when an equality has one operand on each side.
fn cross_equality(expr: &Expr, left: &BTreeSet<usize>, right: &BTreeSet<usize>) -> bool {
    let Expr::Op {
        op: crate::query::OpKind::Eq,
        left: expr_left,
        right: expr_right,
        ..
    } = expr
    else {
        return false;
    };
    let left_refs = expr_left.referenced_rtes();
    let right_refs = expr_right.referenced_rtes();
    let left_on_left = left_refs.iter().all(|index| left.contains(index));
    let right_on_right = right_refs.iter().all(|index| right.contains(index));
    let left_on_right = left_refs.iter().all(|index| right.contains(index));
    let right_on_left = right_refs.iter().all(|index| left.contains(index));
    (left_on_left && right_on_right) || (left_on_right && right_on_left)
}

fn split_hash_operand(expr: &Expr, probe_rtes: &BTreeSet<usize>) -> Option<(Expr, Expr)> {
    let Expr::Op {
        op: crate::query::OpKind::Eq,
        left,
        right,
        ..
    } = expr
    else {
        return None;
    };
    let left_refs = left.referenced_rtes();
    let right_refs = right.referenced_rtes();
    let left_in_probe = left_refs.iter().all(|index| probe_rtes.contains(index));
    let right_in_probe = right_refs.iter().all(|index| probe_rtes.contains(index));
    if left_in_probe && !right_in_probe {
        Some(((**left).clone(), (**right).clone()))
    } else if right_in_probe && !left_in_probe {
        Some(((**right).clone(), (**left).clone()))
    } else {
        None
    }
}

fn mask_of_plan(plan: &Plan) -> BTreeSet<usize> {
    let mut out = BTreeSet::new();
    collect_plan_rtes(plan, &mut out);
    out
}

fn collect_plan_rtes(plan: &Plan, out: &mut BTreeSet<usize>) {
    match plan {
        Plan::SeqScan(scan) => {
            out.insert(scan.rte_index);
        }
        Plan::Filter(node) => collect_plan_rtes(&node.input, out),
        Plan::Project(node) => collect_plan_rtes(&node.input, out),
        Plan::Sort(node) => collect_plan_rtes(&node.input, out),
        Plan::Limit(node) => collect_plan_rtes(&node.input, out),
        Plan::NestedLoopJoin(node) => {
            collect_plan_rtes(&node.left, out);
            collect_plan_rtes(&node.right, out);
        }
        Plan::HashJoin(node) => {
            collect_plan_rtes(&node.probe, out);
            collect_plan_rtes(&node.build, out);
        }
        Plan::HashAggregate(node) => collect_plan_rtes(&node.input, out),
        Plan::Insert(node) => collect_plan_rtes(&node.source, out),
        Plan::Update(node) => collect_plan_rtes(&node.input, out),
        Plan::Delete(node) => collect_plan_rtes(&node.input, out),
        Plan::Result(_) | Plan::Values(_) => {}
    }
}

fn split_conjuncts(expr: Expr) -> Vec<Expr> {
    match expr {
        Expr::Bool {
            op: crate::query::BoolOp::And,
            args,
        } => args.into_iter().flat_map(split_conjuncts).collect(),
        other => vec![other],
    }
}

fn combine_conjuncts(exprs: Vec<Expr>) -> Option<Expr> {
    let mut iter = exprs.into_iter();
    let first = iter.next()?;
    let rest: Vec<Expr> = iter.collect();
    if rest.is_empty() {
        Some(first)
    } else {
        let mut args = vec![first];
        args.extend(rest);
        Some(Expr::Bool {
            op: crate::query::BoolOp::And,
            args,
        })
    }
}

fn has_outer_join(tree: &JoinTree) -> bool {
    match tree {
        JoinTree::Empty | JoinTree::RangeTblRef(_) => false,
        JoinTree::Join(node) => {
            node.join_type.is_outer() || has_outer_join(&node.left) || has_outer_join(&node.right)
        }
    }
}

fn collect_inner_quals(tree: &JoinTree, f: &mut impl FnMut(Expr)) {
    match tree {
        JoinTree::Empty | JoinTree::RangeTblRef(_) => {}
        JoinTree::Join(node) => {
            collect_inner_quals(&node.left, f);
            collect_inner_quals(&node.right, f);
            if !node.join_type.is_outer() {
                for qual in &node.quals {
                    f(qual.clone());
                }
            }
        }
    }
}

fn apply_filters(plan: Plan, filters: Vec<Expr>, model: &CostModel) -> Plan {
    let Some(predicate) = combine_conjuncts(filters) else {
        return plan;
    };
    let select = selectivity(&predicate);
    let rows = plan.rows() * select;
    let cost = Cost::new(
        plan.startup_cost(),
        plan.total_cost() + plan.rows() * model.cpu_operator_cost + rows * model.cpu_tuple_cost,
    );
    let schema = plan.schema().to_vec();
    let width = plan.width();
    Plan::Filter(Filter {
        input: Box::new(plan),
        predicate,
        schema,
        stats: NodeStats::new(cost, rows, width),
    })
}

fn expr_label(expr: &Expr) -> String {
    match expr {
        Expr::Var(var) => var.name.clone(),
        Expr::Func { name, .. } => name.clone(),
        Expr::Aggregate(aggregate) => aggregate.name.clone(),
        Expr::Cast { expr, .. } => expr_label(expr),
        _ => "?column?".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{Planner, combine_conjuncts, split_conjuncts};
    use crate::cost::CostModel;
    use crate::query::Expr;
    use rusty_catalog::{BOOTSTRAP_SUPERUSER, Catalog, PUBLIC_NAMESPACE, RelKind};
    use rusty_types::oid::{OID_INT4, OID_TEXT};

    fn catalog() -> Catalog {
        let mut catalog = Catalog::bootstrap().unwrap();
        for (name, columns) in [
            ("small", vec![("id", OID_INT4)]),
            ("large", vec![("id", OID_INT4), ("payload", OID_TEXT)]),
        ] {
            let relation = catalog
                .create_relation(PUBLIC_NAMESPACE, name, RelKind::Table, BOOTSTRAP_SUPERUSER)
                .unwrap();
            for (index, (column, type_oid)) in columns.iter().enumerate() {
                catalog
                    .add_attribute(
                        relation,
                        rusty_catalog::Attribute::new(
                            *column,
                            rusty_catalog::Oid::new(*type_oid),
                            (index + 1) as i16,
                        )
                        .unwrap(),
                    )
                    .unwrap();
            }
        }
        catalog
    }

    #[test]
    fn split_and_combine_round_trip() {
        let catalog = catalog();
        let query = crate::analyze::analyze_statement(
            &catalog,
            "SELECT * FROM small WHERE id = 1 AND id > 0",
        )
        .unwrap();
        let crate::query::Query::Select(select) = query else {
            panic!("expected select");
        };
        let conjuncts = split_conjuncts(select.where_clause.unwrap());
        assert_eq!(conjuncts.len(), 2);
        let combined = combine_conjuncts(conjuncts).unwrap();
        assert!(matches!(combined, Expr::Bool { .. }));
    }

    #[test]
    fn planner_keeps_the_cost_model() {
        let catalog = catalog();
        let model = CostModel::new();
        let planner = Planner::with_cost_model(&catalog, model);
        assert_eq!(planner.cost_model(), &model);
    }
}
