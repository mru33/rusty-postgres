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

use rusty_catalog::{Catalog, ColumnStatistics};
use rusty_types::oid::{
    OID_BOOL, OID_BPCHAR, OID_INT4, OID_JSONB, OID_NAME, OID_TEXT, OID_VARCHAR,
};

use crate::cost::{
    Cost, CostModel, RelationStats, estimate_groups, join_selectivity_with_stats, selectivity,
    selectivity_with_stats,
};
use crate::error::PlannerError;
use crate::index::{IndexDescriptor, IndexRegistry, PathKey};
use crate::plan::{
    AppendPlan, BitmapHeapScan, BitmapIndexScan, CteScanPlan, DeletePlan, Filter, FunctionCallPlan,
    FunctionScanPlan, Gather, GroupingPlan, HashAggregate, HashJoin, IndexOnlyScan, IndexScan,
    InitPlan, InsertPlan, Limit, MergeJoin, MergePlan, NestedLoopJoin, NodeStats, Plan, PlanColumn,
    Project, RecursiveUnionPlan, ResultPlan, SeqScan, SetOpPlan, SetOpStrategy, Sort, SubPlan,
    SubqueryScan, Unique, UpdatePlan, ValuesPlan, WindowAggPlan, WindowFuncPlan, WorkTableScanPlan,
    concat_schema, schema_width,
};
use crate::query::{
    AnyAllQuantifier, Assignment, BoolOp, Const, ConstValue, DeleteQuery, Expr, FromFunction,
    InsertQuery, InsertSource, JoinTree, JoinType, MergeQuery, OpKind, Query, RangeTblEntry,
    SelectQuery, SortGroupClause, TargetEntry, UpdateQuery, Var, WindowFrame, WindowFrameExclusion,
    WindowFrameMode, WindowFuncExpr,
};

/// A planner bound to one catalog and cost model.
#[derive(Debug, Clone, Copy)]
pub struct Planner<'a> {
    catalog: &'a Catalog,
    model: CostModel,
    indexes: Option<&'a IndexRegistry>,
}

impl<'a> Planner<'a> {
    /// Creates a planner with the default cost model.
    ///
    /// Indexes are taken from the catalog on demand.
    #[must_use]
    pub fn new(catalog: &'a Catalog) -> Self {
        Self {
            catalog,
            model: CostModel::new(),
            indexes: None,
        }
    }

    /// Creates a planner with an explicit cost model.
    #[must_use]
    pub fn with_cost_model(catalog: &'a Catalog, model: CostModel) -> Self {
        Self {
            catalog,
            model,
            indexes: None,
        }
    }

    /// Creates a planner that reads index metadata from `indexes` instead of
    /// the catalog.
    #[must_use]
    pub fn with_indexes(catalog: &'a Catalog, indexes: &'a IndexRegistry) -> Self {
        Self {
            catalog,
            model: CostModel::new(),
            indexes: Some(indexes),
        }
    }

    /// Creates a planner with explicit indexes and cost model.
    #[must_use]
    pub fn with_indexes_and_cost_model(
        catalog: &'a Catalog,
        indexes: &'a IndexRegistry,
        model: CostModel,
    ) -> Self {
        Self {
            catalog,
            model,
            indexes: Some(indexes),
        }
    }

    /// Returns the cost model in use.
    #[must_use]
    pub const fn cost_model(&self) -> &CostModel {
        &self.model
    }

    /// Returns the index descriptors usable for `relation`.
    fn indexes_for(&self, relation: rusty_catalog::Oid) -> Vec<IndexDescriptor> {
        match self.indexes {
            Some(registry) => registry.for_relation(relation).cloned().collect(),
            None => self
                .catalog
                .indexes_on(relation)
                .filter_map(|entry| IndexDescriptor::from_entry(self.catalog, entry))
                .collect(),
        }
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
            Query::Merge(query) => self.plan_merge(query),
            Query::CreateTable(query) => self.plan_create_table(query),
            Query::CreateSchema(query) => self.plan_create_schema(query),
            Query::CreateView(query) => self.plan_create_view(query),
            Query::CreateIndex(query) => self.plan_create_index(query),
            Query::CreateSequence(query) => self.plan_create_sequence(query),
            Query::CreateType(query) => self.plan_create_type(query),
            Query::CreateDomain(query) => self.plan_create_domain(query),
            Query::DropObject(query) => self.plan_drop_object(query),
            Query::Truncate(query) => self.plan_truncate(query),
        }
    }

    // -----------------------------------------------------------------------
    // SELECT
    // -----------------------------------------------------------------------

    fn plan_select(&self, query: &SelectQuery) -> Result<Plan, PlannerError> {
        if let Some(rows) = &query.values {
            let schema: Vec<PlanColumn> = query
                .target_list
                .iter()
                .map(|entry| PlanColumn::new(entry.name.clone(), entry.type_oid()))
                .collect();
            let width = schema_width(&schema).max(1);
            let count = rows.len() as f64;
            let mut plan = Plan::Values(ValuesPlan {
                rows: rows.clone(),
                schema,
                stats: NodeStats::new(
                    Cost::new(0.0, count * self.model.cpu_tuple_cost),
                    count,
                    width,
                ),
            });
            if !query.sort_clause.is_empty() {
                plan = self.plan_sort(plan, &query.sort_clause);
            }
            if query.limit.is_some() || query.offset.is_some() {
                plan = self.plan_limit(plan, query.limit, query.offset.unwrap_or(0));
            }
            return self.wrap_subplans(plan, query, &None);
        }
        if let Some(set_op) = &query.set_op {
            let mut plan = self.plan_set_operation(set_op)?;
            if !query.sort_clause.is_empty() {
                plan = self.plan_sort(plan, &query.sort_clause);
            }
            if query.limit.is_some() || query.offset.is_some() {
                plan = self.plan_limit(plan, query.limit, query.offset.unwrap_or(0));
            }
            return self.wrap_subplans(plan, query, &None);
        }
        let needed = needed_columns(query);
        let semi_joins = find_semi_joins(&query.where_clause);
        let stripped_where;
        let where_clause: &Option<Expr> = if semi_joins.is_empty() {
            &query.where_clause
        } else {
            stripped_where = strip_semi_joins(&query.where_clause);
            &stripped_where
        };
        let distinct_sort = if query.distinct_on.is_empty() {
            Vec::new()
        } else {
            distinct_sort_keys(query)
        };
        let required_sort: Option<&[SortGroupClause]> = if !distinct_sort.is_empty() {
            Some(distinct_sort.as_slice())
        } else if !query.sort_clause.is_empty() {
            Some(query.sort_clause.as_slice())
        } else {
            None
        };
        let mut plan = self.plan_from_where(
            &query.rtable,
            &query.jointree,
            where_clause,
            Some(&needed),
            required_sort,
        )?;
        for semi_join in &semi_joins {
            plan = self.plan_semi_join(plan, semi_join)?;
        }

        plan = self.plan_aggregation(plan, query);

        let windows = collect_window_functions(query);
        plan = self.plan_windows(plan, &windows);

        if query.distinct && query.distinct_on.is_empty() {
            plan = self.plan_distinct(plan, &query.target_list);
        }

        if query.distinct_on.is_empty() {
            let sort_needed = !query.sort_clause.is_empty()
                && !crate::index::pathkeys_satisfy(&plan.pathkeys(), &query.sort_clause);
            // If every sort key is already projected, keep Sort above Project so we
            // don't re-evaluate volatile target expressions. Otherwise sort before
            // projection so sort keys that reference non-projected source columns
            // (e.g. `SELECT t IS NOT NULL FROM t ORDER BY a`) resolve against the
            // pre-projection input.
            if sort_needed && !sort_keys_in_target_list(&query.target_list, &query.sort_clause) {
                plan = self.plan_sort(plan, &query.sort_clause);
                plan = self.plan_project(plan, &query.target_list);
            } else {
                plan = self.plan_project(plan, &query.target_list);
                if sort_needed {
                    plan = self.plan_sort(plan, &query.sort_clause);
                }
            }
        } else {
            let sort_keys = distinct_sort;
            let sort_needed = !crate::index::pathkeys_satisfy(&plan.pathkeys(), &sort_keys);
            let unique_keys: Vec<crate::query::SortGroupClause> = sort_keys
                .iter()
                .take(query.distinct_on.len())
                .cloned()
                .collect();
            let keys_in_project = sort_keys_in_target_list(&query.target_list, &sort_keys);
            if sort_needed && !keys_in_project {
                plan = self.plan_sort(plan, &sort_keys);
                plan = self.plan_unique(plan, &unique_keys);
                plan = self.plan_project(plan, &query.target_list);
            } else if !sort_needed && !keys_in_project {
                // Ordering already satisfied, but Unique still needs keys that the
                // projection would drop.
                plan = self.plan_unique(plan, &unique_keys);
                plan = self.plan_project(plan, &query.target_list);
            } else {
                plan = self.plan_project(plan, &query.target_list);
                if sort_needed {
                    plan = self.plan_sort(plan, &sort_keys);
                }
                plan = self.plan_unique(plan, &unique_keys);
            }
        }

        if query.limit.is_some() || query.offset.is_some() {
            plan = self.plan_limit(plan, query.limit, query.offset.unwrap_or(0));
        }

        self.wrap_subplans(plan, query, where_clause)
    }

    /// Builds the scan/join/filter part shared by `SELECT`, `UPDATE` and
    /// `DELETE`.
    fn plan_from_where(
        &self,
        rtable: &[RangeTblEntry],
        jointree: &JoinTree,
        where_clause: &Option<Expr>,
        needed: Option<&std::collections::BTreeSet<(usize, i16)>>,
        required_sort: Option<&[SortGroupClause]>,
    ) -> Result<Plan, PlannerError> {
        let mut parts = self.classify(rtable, jointree, where_clause);

        if rtable.is_empty() {
            let filter = combine_conjuncts(parts.top_filters);
            let rows = filter.as_ref().map_or(1.0, selectivity);
            return Ok(Plan::Result(ResultPlan {
                one_row: true,
                filter,
                target_list: Vec::new(),
                schema: Vec::new(),
                stats: NodeStats::new(Cost::new(0.0, self.model.cpu_tuple_cost * rows), rows, 0),
            }));
        }

        // A single relation without outer/correlated joining needs no join
        // assembly or scan map: build its access path directly.
        if rtable.len() == 1 && !parts.has_outer {
            let rte = &rtable[0];
            let filters = parts
                .scan_filters
                .remove(&rte.rte_index)
                .unwrap_or_default();
            let scan = self.best_scan(rte, filters, needed, required_sort, rtable)?;
            return Ok(apply_filters(scan, parts.top_filters, &self.model));
        }

        let mut scans = self.build_scans(rtable, parts.scan_filters, needed, required_sort)?;

        if parts.has_outer {
            let base = self.plan_direct_tree(jointree, &mut scans, rtable);
            return Ok(apply_filters(base, parts.top_filters, &self.model));
        }

        let base = self.plan_inner_joins(scans, &parts.join_predicates, rtable);
        Ok(apply_filters(base, parts.top_filters, &self.model))
    }

    fn classify(
        &self,
        rtable: &[RangeTblEntry],
        jointree: &JoinTree,
        where_clause: &Option<Expr>,
    ) -> WhereParts {
        let has_outer = has_outer_join(jointree);
        let has_correlated = rtable.iter().any(rte_is_correlated);
        // Outer joins and correlated (LATERAL) subqueries keep the syntactic
        // join tree: a correlated subquery must stay on the right of a nested
        // loop and is evaluated per left row.
        let preserve_tree = has_outer || has_correlated;
        let mut parts = WhereParts {
            scan_filters: BTreeMap::new(),
            join_predicates: Vec::new(),
            top_filters: Vec::new(),
            has_outer: preserve_tree,
        };
        let mut refs_buffer = Vec::new();

        if let Some(where_clause) = where_clause {
            for_each_conjunct(where_clause, &mut |conjunct| {
                conjunct_rte_refs(conjunct, &mut refs_buffer);
                if refs_buffer.is_empty() {
                    parts.top_filters.push(conjunct.clone());
                } else if preserve_tree {
                    // WHERE runs after outer joins and correlated joins;
                    // pushing it below one would change which rows are
                    // preserved or lose the outer reference.
                    parts.top_filters.push(conjunct.clone());
                } else if refs_buffer.len() == 1 {
                    let rte_index = refs_buffer[0];
                    parts
                        .scan_filters
                        .entry(rte_index)
                        .or_default()
                        .push(conjunct.clone());
                } else {
                    let rels = refs_buffer.iter().copied().collect();
                    parts.join_predicates.push(JoinPredicate {
                        rels,
                        expr: conjunct.clone(),
                    });
                }
            });
        }

        if !preserve_tree {
            collect_inner_quals(jointree, &mut |qual| {
                conjunct_rte_refs(qual, &mut refs_buffer);
                if refs_buffer.len() == 1 {
                    let rte_index = refs_buffer[0];
                    parts
                        .scan_filters
                        .entry(rte_index)
                        .or_default()
                        .push(qual.clone());
                } else {
                    let rels = refs_buffer.iter().copied().collect();
                    parts.join_predicates.push(JoinPredicate {
                        rels,
                        expr: qual.clone(),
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
        mut scan_filters: BTreeMap<usize, Vec<Expr>>,
        needed: Option<&std::collections::BTreeSet<(usize, i16)>>,
        required_sort: Option<&[SortGroupClause]>,
    ) -> Result<ScanMap, PlannerError> {
        let mut scans = Vec::with_capacity(rtable.len());
        for rte in rtable {
            let filters = scan_filters
                .remove(&rte.rte_index)
                .unwrap_or_default();
            let plan = self.best_scan(rte, filters, needed, required_sort, rtable)?;
            scans.push((rte.rte_index, Some(plan)));
        }
        // Match the previous BTreeMap iteration order (ascending RTE index).
        scans.sort_by_key(|(index, _)| *index);
        Ok(scans)
    }

    /// Chooses the cheapest access path for one relation: sequential scan,
    /// index scan, index-only scan or bitmap index + bitmap heap scan.
    fn best_scan(
        &self,
        rte: &RangeTblEntry,
        filters: Vec<Expr>,
        needed: Option<&std::collections::BTreeSet<(usize, i16)>>,
        required_sort: Option<&[SortGroupClause]>,
        rtable: &[RangeTblEntry],
    ) -> Result<Plan, PlannerError> {
        if rte.cte.is_some() {
            return self.cte_scan(rte, filters);
        }
        if let Some(function) = &rte.function {
            let scan = self.function_scan(rte, function);
            return Ok(apply_filters(scan, filters, &self.model));
        }
        if rte.subquery.is_some() {
            return self.subquery_scan(rte, filters);
        }
        let relation_stats = self.relation_stats(rte);
        let schema: Vec<PlanColumn> = rte
            .columns
            .iter()
            .map(|column| PlanColumn::new(&column.name, column.type_oid))
            .collect();
        // A conjunction's selectivity is the product of its conjuncts, so the
        // combined filter expression does not need to be built before the
        // index paths are evaluated.
        let seq_select: f64 = filters
            .iter()
            .map(|expr| self.selectivity_for(expr, rtable))
            .product();
        let mut seq_cost = self.model.seq_scan(relation_stats, seq_select);
        if !self.model.enable_seqscan {
            seq_cost.total += DISABLE_PATH_COST;
        }
        let seq_rows = relation_stats.tuples * seq_select;
        let seq_effective = effective_cost(
            &self.model,
            seq_cost,
            seq_rows,
            relation_stats.width,
            &[],
            required_sort,
        );
        let mut best_effective = seq_effective;

        // Parallel sequential scan, if cheaper. The plan itself is built only
        // after the index paths have been compared, so the filter is moved
        // into exactly one node.
        let workers = self.model.parallel_workers(relation_stats.pages);
        let gather = if workers > 0 && self.model.enable_seqscan {
            let gather_cost = self.model.gather(seq_cost, seq_rows, workers);
            let gather_effective = effective_cost(
                &self.model,
                gather_cost,
                seq_rows,
                relation_stats.width,
                &[],
                required_sort,
            );
            if gather_effective < best_effective {
                best_effective = gather_effective;
                Some((gather_cost, gather_effective, workers))
            } else {
                None
            }
        } else {
            None
        };

        let mut best_index: Option<Plan> = None;

        for index in self.indexes_for(rte.relation_oid) {
            let Some(resolved) = self.resolve_index(rte, &index) else {
                continue;
            };
            if let Some(predicate) = &resolved.predicate {
                if !conjuncts_imply(&filters, predicate) {
                    continue;
                }
            }
            let condition_selectivity =
                |expr: &Expr| self.selectivity_for(expr, rtable);
            let is_gin = index.is_gin();
            let matched = if is_gin {
                match_gin_index(&resolved, rte.rte_index, &filters)
            } else {
                match_index(&resolved, rte.rte_index, &filters, &condition_selectivity).or_else(
                    || {
                        if !index.supports_ordering() {
                            return None;
                        }
                        required_sort.and_then(|sort| {
                            match_order_only(&resolved, rte.rte_index, &rte.alias, sort)
                        })
                    },
                )
            };
            let Some(matched) = matched else {
                continue;
            };
            let remaining: Vec<Expr> = filters
                .iter()
                .enumerate()
                .filter(|(position, _)| !matched.used.contains(position))
                .map(|(_, expr)| expr.clone())
                .collect();
            let residual = combine_conjuncts(remaining);
            let residual_select = residual
                .as_ref()
                .map_or(1.0, |expr| self.selectivity_for(expr, rtable));
            let index_pages = index.page_estimate(relation_stats.pages);
            let index_tuples = index.tuple_estimate(relation_stats.tuples);
            let index_rows = index_tuples * matched.selectivity;
            let heap_rows = relation_stats.tuples * matched.selectivity;
            let output_rows = heap_rows * residual_select;
            let pathkeys = if !index.supports_ordering() {
                Vec::new()
            } else {
                resolved_pathkeys(
                    &resolved,
                    rte.rte_index,
                    &rte.alias,
                    matched.equality_prefix,
                )

            };
            let effective = |cost: Cost| -> f64 {
                match required_sort {
                    Some(sort)
                        if !sort.is_empty() && !crate::index::pathkeys_satisfy(&pathkeys, sort) =>
                    {
                        self.model
                            .sort(cost, output_rows, relation_stats.width)
                            .total
                    }
                    _ => cost.total,
                }
            };

            if self.model.enable_indexscan {
                let mut cost = self.model.index_scan(
                    relation_stats,
                    matched.selectivity,
                    index.correlation,
                    index_pages,
                    index_tuples,
                );
                cost.total += heap_rows * residual_select * self.model.cpu_operator_cost;
                let candidate = effective(cost);
                if candidate < best_effective {
                    best_effective = candidate;
                    best_index = Some(Plan::IndexScan(IndexScan {
                        rte_index: rte.rte_index,
                        alias: rte.alias.clone(),
                        relation_name: rte.relation_name.clone(),
                        relation_oid: rte.relation_oid,
                        index_name: index.name.clone(),
                        index_oid: index.oid,
                        index_cond: matched.conditions.clone(),
                        filter: residual.clone(),
                        pathkeys: pathkeys.clone(),
                        schema: schema.clone(),
                        stats: NodeStats::new(cost, output_rows, relation_stats.width),
                    }));
                }

                if index.supports_index_only()
                    && index_covers(needed, rte.rte_index, &resolved)
                {
                    let mut cost = self.model.index_only_scan(
                        relation_stats,
                        matched.selectivity,
                        index_pages,
                        index_tuples,
                        index.all_visible_fraction,
                    );
                    cost.total += heap_rows * residual_select * self.model.cpu_operator_cost;
                    let candidate = effective(cost);
                    if candidate < best_effective {
                        best_effective = candidate;
                        best_index = Some(Plan::IndexOnlyScan(IndexOnlyScan {
                            rte_index: rte.rte_index,
                            alias: rte.alias.clone(),
                            relation_name: rte.relation_name.clone(),
                            relation_oid: rte.relation_oid,
                            index_name: index.name.clone(),
                            index_oid: index.oid,
                            index_cond: matched.conditions.clone(),
                            filter: residual.clone(),
                            pathkeys: pathkeys.clone(),
                            heap_fetches: heap_rows * (1.0 - index.all_visible_fraction),
                            schema: schema.clone(),
                            stats: NodeStats::new(cost, output_rows, relation_stats.width),
                        }));
                    }
                }
            }

            if self.model.enable_bitmapscan {
                let bitmap_cost =
                    self.model
                        .bitmap_index(index_pages, index_tuples, matched.selectivity);
                let mut heap_cost = self.model.bitmap_heap(
                    bitmap_cost,
                    relation_stats,
                    matched.selectivity,
                    index.correlation,
                );
                heap_cost.total += heap_rows * residual_select * self.model.cpu_operator_cost;
                let candidate = effective(heap_cost);
                if candidate < best_effective {
                    best_effective = candidate;
                    let index_plan = Plan::BitmapIndexScan(BitmapIndexScan {
                        index_name: index.name.clone(),
                        index_oid: index.oid,
                        index_cond: matched.conditions.clone(),
                        stats: NodeStats::new(bitmap_cost, index_rows, 0),
                    });
                    best_index = Some(Plan::BitmapHeapScan(BitmapHeapScan {
                        input: Box::new(index_plan),
                        alias: rte.alias.clone(),
                        relation_name: rte.relation_name.clone(),
                        relation_oid: rte.relation_oid,
                        recheck_cond: combine_conjuncts(matched.conditions.clone()),
                        filter: residual,
                        schema: schema.clone(),
                        stats: NodeStats::new(heap_cost, output_rows, relation_stats.width),
                    }));
                }
            }
        }

        if let Some(index_plan) = best_index {
            return Ok(index_plan);
        }

        // No index path beat the sequential scan; build it now, consuming the
        // filter expressions instead of cloning them.
        let seq_filter = combine_conjuncts(filters);
        if let Some((gather_cost, _gather_effective, workers)) = gather {
            let parallel_scan = Plan::SeqScan(SeqScan {
                rte_index: rte.rte_index,
                alias: rte.alias.clone(),
                relation_name: rte.relation_name.clone(),
                relation_oid: rte.relation_oid,
                filter: seq_filter,
                parallel_aware: true,
                schema: schema.clone(),
                stats: NodeStats::new(seq_cost, seq_rows, relation_stats.width),
            });
            Ok(Plan::Gather(Gather {
                input: Box::new(parallel_scan),
                workers,
                single_copy: false,
                schema,
                stats: NodeStats::new(gather_cost, seq_rows, relation_stats.width),
            }))
        } else {
            Ok(Plan::SeqScan(SeqScan {
                rte_index: rte.rte_index,
                alias: rte.alias.clone(),
                relation_name: rte.relation_name.clone(),
                relation_oid: rte.relation_oid,
                filter: seq_filter,
                parallel_aware: false,
                schema,
                stats: NodeStats::new(
                    seq_cost,
                    relation_stats.tuples * seq_select,
                    relation_stats.width,
                ),
            }))
        }
    }

    /// Plans a range-table entry that scans a common table expression.
    ///
    /// Materialized CTEs become a [`Plan::CteScan`] over their body; inlined
    /// CTEs reuse the ordinary subquery path. Recursive CTEs whose body is a
    /// set operation become a [`Plan::RecursiveUnion`] with a working-table
    /// scan and a recursion depth guard.
    fn cte_scan(&self, rte: &RangeTblEntry, filters: Vec<Expr>) -> Result<Plan, PlannerError> {
        let reference = rte
            .cte
            .as_ref()
            .expect("cte_scan is only called for CTE entries");
        let subquery = rte
            .subquery
            .as_ref()
            .expect("CTE entries carry their analyzed query");
        let schema: Vec<PlanColumn> = rte
            .columns
            .iter()
            .map(|column| PlanColumn::new(&column.name, column.type_oid))
            .collect();
        let width = schema_width(&schema).max(1);
        if reference.self_reference {
            let scan = Plan::WorkTableScan(WorkTableScanPlan {
                cte_index: reference.index,
                name: reference.name.clone(),
                schema,
                stats: NodeStats::new(Cost::ZERO, 1.0, width),
            });
            return Ok(apply_filters(scan, filters, &self.model));
        }
        if reference.recursive {
            if let Some(set_op) = &subquery.set_op {
                let seed = self.plan_select(&set_op.left)?;
                let recursive_term = self.plan_select(&set_op.right)?;
                let working_table = Plan::WorkTableScan(WorkTableScanPlan {
                    cte_index: reference.index,
                    name: reference.name.clone(),
                    schema: schema.clone(),
                    stats: NodeStats::new(Cost::ZERO, seed.rows(), width),
                });
                let rows = seed.rows();
                let cost = Cost::new(
                    seed.startup_cost(),
                    seed.total_cost() + recursive_term.total_cost() * 10.0,
                );
                let union = Plan::RecursiveUnion(RecursiveUnionPlan {
                    seed: Box::new(seed),
                    working_table: Box::new(working_table),
                    recursive_term: Box::new(recursive_term),
                    all: set_op.all,
                    max_depth: crate::plan::DEFAULT_RECURSION_DEPTH,
                    schema,
                    stats: NodeStats::new(cost, rows, width),
                });
                return Ok(apply_filters(union, filters, &self.model));
            }
        }
        if reference.materialized {
            let subplan = self.plan_select(subquery)?;
            let scan = Plan::CteScan(CteScanPlan {
                cte_index: reference.index,
                name: reference.name.clone(),
                stats: NodeStats::new(subplan.cost(), subplan.rows(), width),
                schema,
                subplan: Box::new(subplan),
            });
            return Ok(apply_filters(scan, filters, &self.model));
        }
        self.subquery_scan(rte, filters)
    }

    /// Plans a range-table entry that scans set-returning functions in `FROM`.
    fn function_scan(&self, rte: &RangeTblEntry, function: &FromFunction) -> Plan {
        let schema: Vec<PlanColumn> = rte
            .columns
            .iter()
            .map(|column| PlanColumn::new(&column.name, column.type_oid))
            .collect();
        let width = schema_width(&schema).max(1);
        let params = from_function_params(function);
        let functions: Vec<FunctionCallPlan> = function
            .functions
            .iter()
            .map(|call| FunctionCallPlan {
                name: call.name.clone(),
                args: call.args.clone(),
                record: call.record.clone(),
            })
            .collect();
        let rows = 100.0;
        let cost = Cost::new(0.0, rows * self.model.cpu_tuple_cost);
        Plan::FunctionScan(FunctionScanPlan {
            rte_index: rte.rte_index,
            alias: rte.alias.clone(),
            functions,
            with_ordinality: function.with_ordinality,
            params,
            schema,
            stats: NodeStats::new(cost, rows, width),
        })
    }

    /// Plans a range-table entry that is a subquery in `FROM`.
    ///
    /// Predicates are pushed into the subquery only when it is a plain
    /// `SELECT` (no set operation, grouping, `HAVING`, `DISTINCT`, `LIMIT` or
    /// `OFFSET`), none of its target expressions is an aggregate or window
    /// function, and the predicate is a simple comparison/`IS NULL` on one of
    /// its output columns. Otherwise the predicate is evaluated above the
    /// subquery.
    fn subquery_scan(&self, rte: &RangeTblEntry, filters: Vec<Expr>) -> Result<Plan, PlannerError> {
        let subquery = rte
            .subquery
            .as_ref()
            .expect("subquery_scan is only called for subquery entries");
        let (correlated, params) = subquery_correlation(subquery);
        let (subquery, remaining) = pushdown_into_subquery(rte.rte_index, subquery, &filters);
        let subplan = self.plan_select(&subquery)?;
        let schema: Vec<PlanColumn> = rte
            .columns
            .iter()
            .map(|column| PlanColumn::new(&column.name, column.type_oid))
            .collect();
        let width = schema_width(&schema).max(1);
        let residual = combine_conjuncts(remaining);
        let residual_select = residual.as_ref().map_or(1.0, selectivity);
        let rows = subplan.rows() * residual_select;
        let cost = Cost::new(
            subplan.startup_cost(),
            subplan.total_cost() + rows * self.model.cpu_tuple_cost,
        );
        Ok(Plan::SubqueryScan(SubqueryScan {
            rte_index: rte.rte_index,
            alias: rte.alias.clone(),
            subplan: Box::new(subplan),
            filter: residual,
            correlated,
            params,
            schema,
            stats: NodeStats::new(cost, rows, width),
        }))
    }

    /// Turns an uncorrelated `IN (SELECT ...)`/`NOT IN (SELECT ...)` into a
    /// hash semi/anti join.
    ///
    /// `NOT IN` uses a null-aware anti join: outer rows with a NULL key are
    /// dropped and a NULL key on the inner side suppresses every result. When
    /// the inner key is statically NULL the result is known to be empty.
    fn plan_semi_join(&self, outer: Plan, semi_join: &SemiJoin) -> Result<Plan, PlannerError> {
        let inner = self.plan_select(&semi_join.subquery)?;
        let inner_key = semi_join.subquery.target_list[0].expr.clone();
        if semi_join.negated && is_null_const(&inner_key) {
            let schema = outer.schema().to_vec();
            let width = outer.width();
            let cost = outer.cost();
            return Ok(Plan::Filter(Filter {
                input: Box::new(outer),
                predicate: Expr::Const(Const {
                    value: ConstValue::Boolean(false),
                    const_type: OID_BOOL,
                }),
                schema,
                stats: NodeStats::new(cost, 0.0, width),
            }));
        }
        let join_type = if semi_join.negated {
            JoinType::Anti
        } else {
            JoinType::Semi
        };
        let match_fraction = (inner.rows() / outer.rows().max(1.0)).clamp(0.0, 1.0);
        let mut rows = match join_type {
            JoinType::Semi => outer.rows() * match_fraction,
            _ => outer.rows() * (1.0 - match_fraction),
        };
        let null_aware = semi_join.negated;
        if null_aware {
            rows *= (1.0 - crate::cost::DEFAULT_NULL_FRACTION).powi(2);
        }
        let selectivity = match_fraction.max(crate::cost::MIN_SELECTIVITY);
        let hash_cost = self.model.hash_join(
            inner.cost(),
            outer.cost(),
            inner.rows(),
            outer.rows(),
            selectivity,
        );
        let schema = outer.schema().to_vec();
        let width = outer.width();
        let join_filter = if null_aware {
            Some(Expr::IsNull {
                expr: Box::new(inner_key.clone()),
                negated: true,
            })
        } else {
            None
        };
        let mut best_plan = Plan::HashJoin(HashJoin {
            build: Box::new(inner.clone()),
            probe: Box::new(outer.clone()),
            join_type,
            hash_condition: vec![(semi_join.left.clone(), inner_key.clone())],
            join_filter: join_filter.clone(),
            null_aware,
            parallel_aware: false,
            schema: schema.clone(),
            stats: NodeStats::new(hash_cost, rows, width),
        });
        let best_cost = hash_cost;

        if self.model.enable_mergejoin {
            let required = vec![PathKey::ascending(semi_join.left.clone())];
            let required_sort = vec![SortGroupClause {
                expr: semi_join.left.clone(),
                ascending: true,
                nulls_first: false,
            }];
            let left_plan = if crate::index::pathkeys_match(&outer.pathkeys(), &required) {
                outer.clone()
            } else {
                self.plan_sort(outer.clone(), &required_sort)
            };
            let right_plan = if crate::index::pathkeys_match(&inner.pathkeys(), &required) {
                inner.clone()
            } else {
                self.plan_sort(inner.clone(), &required_sort)
            };
            let merge_cost = self.model.merge_join(
                left_plan.cost(),
                right_plan.cost(),
                left_plan.rows(),
                right_plan.rows(),
                selectivity,
                1,
            );
            if !self.model.enable_hashjoin || merge_cost.total < best_cost.total {
                best_plan = Plan::MergeJoin(MergeJoin {
                    left: Box::new(left_plan),
                    right: Box::new(right_plan),
                    join_type,
                    merge_clauses: vec![(semi_join.left.clone(), inner_key)],
                    join_filter,
                    null_aware,
                    schema,
                    stats: NodeStats::new(merge_cost, rows, width),
                });
            }
        }
        Ok(best_plan)
    }

    /// Attaches uncorrelated subqueries as [`Plan::InitPlan`] and correlated
    /// ones as [`Plan::SubPlan`] wrappers around the finished plan.
    fn wrap_subplans(
        &self,
        mut plan: Plan,
        query: &SelectQuery,
        where_clause: &Option<Expr>,
    ) -> Result<Plan, PlannerError> {
        let mut subqueries: Vec<(&SelectQuery, crate::query::SubPlanKind)> = Vec::new();
        for entry in &query.target_list {
            entry.expr.collect_subqueries(&mut subqueries);
        }
        if let Some(where_clause) = where_clause {
            where_clause.collect_subqueries(&mut subqueries);
        }
        if let Some(having) = &query.having {
            having.collect_subqueries(&mut subqueries);
        }
        for clause in &query.sort_clause {
            clause.expr.collect_subqueries(&mut subqueries);
        }
        for expr in &query.distinct_on {
            expr.collect_subqueries(&mut subqueries);
        }
        if let Some(rows) = &query.values {
            for row in rows {
                for expr in row {
                    expr.collect_subqueries(&mut subqueries);
                }
            }
        }

        for (index, (subquery, kind)) in subqueries.iter().enumerate().rev() {
            let subplan = self.plan_select(subquery)?;
            let (correlated, params) = subquery_correlation(subquery);
            let multiplier = if correlated {
                plan.rows().max(1.0)
            } else {
                1.0
            };
            let stats = NodeStats::new(
                Cost::new(
                    plan.startup_cost() + subplan.startup_cost(),
                    plan.total_cost() + subplan.total_cost() * multiplier,
                ),
                plan.rows(),
                plan.width(),
            );
            let id = index + 1;
            plan = if correlated {
                Plan::SubPlan(SubPlan {
                    id,
                    kind: *kind,
                    subplan: Box::new(subplan),
                    params,
                    parent: Box::new(plan),
                    stats,
                })
            } else {
                Plan::InitPlan(InitPlan {
                    id,
                    kind: *kind,
                    subplan: Box::new(subplan),
                    parent: Box::new(plan),
                    stats,
                })
            };
        }
        Ok(plan)
    }

    fn relation_stats(&self, rte: &RangeTblEntry) -> RelationStats {
        match self.catalog.relation_by_oid(rte.relation_oid) {
            Ok(relation) => {
                if relation.reltuples < 0.0 {
                    return RelationStats::placeholder(relation);
                }
                match self.catalog.relation_statistics(rte.relation_oid) {
                    Some(statistics) => RelationStats::from_statistics(relation, statistics),
                    None => RelationStats::from_relation(relation),
                }
            }
            Err(_) => RelationStats::new(
                crate::cost::DEFAULT_TABLE_PAGES,
                crate::cost::DEFAULT_TABLE_TUPLES,
                crate::cost::DEFAULT_TUPLE_WIDTH,
            ),
        }
    }

    /// Returns the column statistics for a variable of the current query, if
    /// `ANALYZE` has collected any.
    fn column_statistics<'s>(
        &'s self,
        rtable: &[RangeTblEntry],
        var: &Var,
    ) -> Option<&'s ColumnStatistics> {
        if var.varlevelsup != 0 {
            return None;
        }
        let rte = rtable.iter().find(|rte| rte.rte_index == var.varno)?;
        self.catalog
            .relation_statistics(rte.relation_oid)?
            .column(var.varattno)
    }

    /// Estimates filter selectivity using collected column statistics when
    /// available, falling back to the default selectivity constants.
    fn selectivity_for(&self, expr: &Expr, rtable: &[RangeTblEntry]) -> f64 {
        let lookup = |var: &Var| self.column_statistics(rtable, var);
        selectivity_with_stats(expr, &lookup)
    }

    /// Estimates join selectivity using collected distinct counts when both
    /// equality operands are analyzed columns.
    fn join_selectivity_for(
        &self,
        quals: &[Expr],
        left_rows: f64,
        right_rows: f64,
        rtable: &[RangeTblEntry],
    ) -> f64 {
        let lookup = |var: &Var| self.column_statistics(rtable, var);
        join_selectivity_with_stats(quals, left_rows, right_rows, &lookup)
    }

    /// Borrowed-predicate form of [`Self::join_selectivity_for`].
    fn join_selectivity_for_refs(
        &self,
        quals: &[&Expr],
        left_rows: f64,
        right_rows: f64,
        rtable: &[RangeTblEntry],
    ) -> f64 {
        let lookup = |var: &Var| self.column_statistics(rtable, var);
        crate::cost::join_selectivity_refs(quals, left_rows, right_rows, &lookup)
    }

    /// Builds the join tree for a query whose joins are all inner or cross.
    fn plan_inner_joins(
        &self,
        mut scans: ScanMap,
        predicates: &[JoinPredicate],
        rtable: &[RangeTblEntry],
    ) -> Plan {
        if scans.is_empty() {
            return Plan::Result(ResultPlan {
                one_row: true,
                filter: None,
                target_list: Vec::new(),
                schema: Vec::new(),
                stats: NodeStats::new(Cost::new(0.0, 0.0), 1.0, 0),
            });
        }
        if scans.len() == 1 {
            return scans
                .into_iter()
                .next()
                .and_then(|(_, plan)| plan)
                .expect("scan map has one entry");
        }
        let relations: Vec<Relation<'_>> = scans
            .iter()
            .filter_map(|(index, plan)| {
                plan.as_ref().map(|plan| Relation {
                    rte_index: *index,
                    plan,
                })
            })
            .collect();
        let tree = if relations.len() <= 8 {
            self.dynamic_programming_join(&relations, predicates, rtable)
        } else {
            self.greedy_join(&relations, predicates, rtable)
        };
        drop(relations);
        self.build_join_plan(&tree, &mut scans, predicates, rtable)
    }

    fn dynamic_programming_join(
        &self,
        relations: &[Relation<'_>],
        predicates: &[JoinPredicate],
        rtable: &[RangeTblEntry],
    ) -> JoinTreePlan {
        let count = relations.len();
        let full = (1usize << count) - 1;
        let mut best: Vec<Vec<DpEntry>> = vec![Vec::new(); 1 << count];
        for (index, relation) in relations.iter().enumerate() {
            best[1 << index] = vec![DpEntry {
                cost: relation.plan.cost(),
                rows: relation.plan.rows(),
                width: relation.plan.width(),
                pathkeys: relation.plan.pathkeys(),
                tree: JoinTreePlan::Leaf(relation.rte_index),
            }];
        }

        for subset in 1..=full {
            if subset.count_ones() < 2 {
                continue;
            }
            let lowest = subset & subset.wrapping_neg();
            let mut left_mask = (subset - 1) & subset;
            let mut candidates = Vec::new();
            while left_mask > 0 {
                if left_mask & lowest != 0 {
                    let right_mask = subset ^ left_mask;
                    if right_mask != 0 {
                        let left_rtes = mask_rtes(left_mask, relations);
                        let right_rtes = mask_rtes(right_mask, relations);
                        let available = available_predicates(predicates, &left_rtes, &right_rtes);
                        for left in &best[left_mask] {
                            for right in &best[right_mask] {
                                candidates.push(self.join_candidate(
                                    left, right, predicates, &available, rtable,
                                ));
                            }
                        }
                    }
                }
                left_mask = (left_mask - 1) & subset;
            }
            best[subset] = prune_entries(candidates);
        }

        best[full]
            .iter()
            .min_by(|left, right| {
                left.cost
                    .total
                    .total_cmp(&right.cost.total)
                    .then_with(|| left.rows.total_cmp(&right.rows))
            })
            .map_or_else(
                || JoinTreePlan::Leaf(relations[0].rte_index),
                |entry| entry.tree.clone(),
            )
    }

    fn greedy_join(
        &self,
        relations: &[Relation<'_>],
        predicates: &[JoinPredicate],
        rtable: &[RangeTblEntry],
    ) -> JoinTreePlan {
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
        let mut width = relations[start].plan.width();
        let mut pathkeys = relations[start].plan.pathkeys();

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
                    width,
                    pathkeys: pathkeys.clone(),
                    tree: tree.clone(),
                };
                let right = DpEntry {
                    cost: relation.plan.cost(),
                    rows: relation.plan.rows(),
                    width: relation.plan.width(),
                    pathkeys: relation.plan.pathkeys(),
                    tree: JoinTreePlan::Leaf(relation.rte_index),
                };
                let candidate =
                    self.join_candidate(&left, &right, predicates, &available, rtable);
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
            width = entry.width;
            pathkeys = entry.pathkeys;
        }
        tree
    }

    fn join_candidate(
        &self,
        left: &DpEntry,
        right: &DpEntry,
        predicates: &[JoinPredicate],
        available: &[usize],
        rtable: &[RangeTblEntry],
    ) -> DpEntry {
        let expr_refs: Vec<&Expr> = available
            .iter()
            .map(|index| &predicates[*index].expr)
            .collect();
        let select = self.join_selectivity_for_refs(&expr_refs, left.rows, right.rows, rtable);
        let mut rows = left.rows * right.rows * select;
        if left.rows > 0.0 && right.rows > 0.0 {
            rows = rows.max(1.0);
        }
        let left_rtes = left.tree.rtes();
        let right_rtes = right.tree.rtes();
        let mut best: Option<(Cost, JoinMethod, Vec<PathKey>)> = None;

        if self.model.enable_hashjoin {
            let build_left = left.rows <= right.rows;
            let (build, probe) = if build_left {
                (left, right)
            } else {
                (right, left)
            };
            let cost = self
                .model
                .hash_join(build.cost, probe.cost, build.rows, probe.rows, select);
            let mut chosen_cost = cost;
            let mut method = JoinMethod::Hash {
                build_left,
                parallel_workers: 0,
            };
            let workers = self.model.max_parallel_workers_per_gather;
            if workers > 0 {
                let gather = self.model.gather(cost, rows, workers);
                if gather.total < chosen_cost.total {
                    chosen_cost = gather;
                    method = JoinMethod::Hash {
                        build_left,
                        parallel_workers: workers,
                    };
                }
            }
            consider(&mut best, chosen_cost, method, Vec::new());
        }

        let merge_pairs: Vec<(Expr, Expr)> = available
            .iter()
            .filter_map(|index| merge_pair(&predicates[*index].expr, &left_rtes, &right_rtes))
            .collect();
        if self.model.enable_mergejoin && !merge_pairs.is_empty() {
            let required: Vec<PathKey> = merge_pairs
                .iter()
                .map(|(left_key, _)| PathKey::ascending(left_key.clone()))
                .collect();
            let left_cost = if crate::index::pathkeys_match(&left.pathkeys, &required) {
                left.cost
            } else {
                self.model.sort(left.cost, left.rows, left.width)
            };
            let right_cost = if crate::index::pathkeys_match(&right.pathkeys, &required) {
                right.cost
            } else {
                self.model.sort(right.cost, right.rows, right.width)
            };
            let cost = self.model.merge_join(
                left_cost,
                right_cost,
                left.rows,
                right.rows,
                select,
                merge_pairs.len(),
            );
            consider(
                &mut best,
                cost,
                JoinMethod::Merge { keys: merge_pairs },
                required,
            );
        }

        if self.model.enable_nestloop {
            let cost = self.model.nested_loop(
                left.cost,
                right.cost,
                left.rows,
                right.rows,
                select,
                available.len(),
            );
            consider(&mut best, cost, JoinMethod::NestedLoop, Vec::new());
        }

        let (cost, method, pathkeys) = best.unwrap_or_else(|| {
            let cost = self.model.nested_loop(
                left.cost,
                right.cost,
                left.rows,
                right.rows,
                select,
                available.len(),
            );
            (cost, JoinMethod::NestedLoop, Vec::new())
        });

        DpEntry {
            cost,
            rows,
            width: left.width.saturating_add(right.width),
            pathkeys,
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
        scans: &mut ScanMap,
        predicates: &[JoinPredicate],
        rtable: &[RangeTblEntry],
    ) -> Plan {
        match tree {
            JoinTreePlan::Leaf(index) => take_scan(scans, *index).unwrap_or_else(|| {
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
                let left_plan = self.build_join_plan(left, &mut *scans, predicates, rtable);
                let right_plan = self.build_join_plan(right, &mut *scans, predicates, rtable);
                let schema = concat_schema(left_plan.schema(), right_plan.schema());
                let width = schema_width(&schema);
                let stats = NodeStats::new(*cost, *rows, width.max(1));
                let exprs: Vec<Expr> = used
                    .iter()
                    .map(|index| predicates[*index].expr.clone())
                    .collect();
                match method {
                    JoinMethod::Hash {
                        build_left,
                        parallel_workers,
                    } => {
                        let probe_rtes: BTreeSet<usize> = if *build_left {
                            right.rtes()
                        } else {
                            left.rtes()
                        };
                        let mut hash_condition = Vec::new();
                        let mut join_filter = Vec::new();
                        for expr in &exprs {
                            if let Some(pair) = split_hash_operand(expr, &probe_rtes) {
                                hash_condition.push(pair);
                            } else {
                                join_filter.push(expr.clone());
                            }
                        }
                        let select = self.join_selectivity_for(
                            &exprs,
                            left_plan.rows(),
                            right_plan.rows(),
                            rtable,
                        );
                        let (build, probe) = if *build_left {
                            (left_plan, right_plan)
                        } else {
                            (right_plan, left_plan)
                        };
                        let base_cost = self.model.hash_join(
                            build.cost(),
                            probe.cost(),
                            build.rows(),
                            probe.rows(),
                            select,
                        );
                        let hash_plan = Plan::HashJoin(HashJoin {
                            build: Box::new(build),
                            probe: Box::new(probe),
                            join_type: JoinType::Inner,
                            hash_condition,
                            join_filter: combine_conjuncts(join_filter),
                            null_aware: false,
                            parallel_aware: *parallel_workers > 0,
                            schema: schema.clone(),
                            stats: NodeStats::new(base_cost, *rows, width.max(1)),
                        });
                        if *parallel_workers > 0 {
                            let gather_cost =
                                self.model.gather(base_cost, *rows, *parallel_workers);
                            let gather_schema = hash_plan.schema().to_vec();
                            Plan::Gather(Gather {
                                input: Box::new(hash_plan),
                                workers: *parallel_workers,
                                single_copy: false,
                                schema: gather_schema,
                                stats: NodeStats::new(gather_cost, *rows, width.max(1)),
                            })
                        } else {
                            hash_plan
                        }
                    }
                    JoinMethod::Merge { keys } => {
                        let required: Vec<SortGroupClause> = keys
                            .iter()
                            .map(|(left_key, _)| SortGroupClause {
                                expr: left_key.clone(),
                                ascending: true,
                                nulls_first: false,
                            })
                            .collect();
                        let left_plan =
                            if crate::index::pathkeys_satisfy(&left_plan.pathkeys(), &required) {
                                left_plan
                            } else {
                                self.plan_sort(left_plan, &required)
                            };
                        let right_plan =
                            if crate::index::pathkeys_satisfy(&right_plan.pathkeys(), &required) {
                                right_plan
                            } else {
                                self.plan_sort(right_plan, &required)
                            };
                        let select = self.join_selectivity_for(
                            &exprs,
                            left_plan.rows(),
                            right_plan.rows(),
                            rtable,
                        );
                        let cost = self.model.merge_join(
                            left_plan.cost(),
                            right_plan.cost(),
                            left_plan.rows(),
                            right_plan.rows(),
                            select,
                            keys.len(),
                        );
                        let join_filter = combine_conjuncts(
                            exprs
                                .iter()
                                .filter(|expr| !is_merge_key(expr, keys))
                                .cloned()
                                .collect(),
                        );
                        Plan::MergeJoin(MergeJoin {
                            left: Box::new(left_plan),
                            right: Box::new(right_plan),
                            join_type: JoinType::Inner,
                            merge_clauses: keys.clone(),
                            join_filter,
                            null_aware: false,
                            schema,
                            stats: NodeStats::new(cost, *rows, width.max(1)),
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
    fn plan_direct_tree(
        &self,
        tree: &JoinTree,
        scans: &mut ScanMap,
        rtable: &[RangeTblEntry],
    ) -> Plan {
        match tree {
            JoinTree::Empty => Plan::Result(ResultPlan {
                one_row: true,
                filter: None,
                target_list: Vec::new(),
                schema: Vec::new(),
                stats: NodeStats::new(Cost::new(0.0, 0.0), 1.0, 0),
            }),
            JoinTree::RangeTblRef(index) => take_scan(scans, *index).unwrap_or_else(|| {
                Plan::Result(ResultPlan {
                    one_row: true,
                    filter: None,
                    target_list: Vec::new(),
                    schema: Vec::new(),
                    stats: NodeStats::new(Cost::new(0.0, 0.0), 1.0, 0),
                })
            }),
            JoinTree::Join(node) => {
                let left = self.plan_direct_tree(&node.left, &mut *scans, rtable);
                let right = self.plan_direct_tree(&node.right, &mut *scans, rtable);
                let schema = concat_schema(left.schema(), right.schema());
                let width = schema_width(&schema).max(1);
                let select =
                    self.join_selectivity_for(&node.quals, left.rows(), right.rows(), rtable);
                let mut rows = left.rows() * right.rows() * select;
                if left.rows() > 0.0 && right.rows() > 0.0 {
                    rows = rows.max(1.0);
                }
                rows = match node.join_type {
                    JoinType::Left => rows.max(left.rows()),
                    JoinType::Right => rows.max(right.rows()),
                    JoinType::Full => rows.max(left.rows().max(right.rows())),
                    JoinType::Inner | JoinType::Cross | JoinType::Semi | JoinType::Anti => rows,
                };
                let join_type = match node.join_type {
                    JoinType::Cross => JoinType::Inner,
                    other => other,
                };
                let condition = combine_conjuncts(node.quals.clone());
                let left_rtes = mask_of_plan(&left);
                let right_rtes = mask_of_plan(&right);
                let has_correlated =
                    plan_has_correlated_subquery(&left) || plan_has_correlated_subquery(&right);
                let hashable = !has_correlated
                    && join_type == JoinType::Inner
                    && node
                        .quals
                        .iter()
                        .any(|qual| cross_equality(qual, &left_rtes, &right_rtes));
                let mut best_cost = self.model.nested_loop(
                    left.cost(),
                    right.cost(),
                    left.rows(),
                    right.rows(),
                    select,
                    node.quals.len(),
                );
                let mut best_plan = Plan::NestedLoopJoin(NestedLoopJoin {
                    left: Box::new(left.clone()),
                    right: Box::new(right.clone()),
                    join_type,
                    condition: condition.clone(),
                    schema: schema.clone(),
                    stats: NodeStats::new(best_cost, rows, width),
                });

                if hashable {
                    let build_left = left.rows() <= right.rows();
                    let (build, probe) = if build_left {
                        (&left, &right)
                    } else {
                        (&right, &left)
                    };
                    let cost = self.model.hash_join(
                        build.cost(),
                        probe.cost(),
                        build.rows(),
                        probe.rows(),
                        select,
                    );
                    if cost.total < best_cost.total {
                        best_cost = cost;
                        let probe_rtes = mask_of_plan(probe);
                        let mut hash_condition = Vec::new();
                        let mut join_filter = Vec::new();
                        for expr in node.quals.clone() {
                            if let Some(pair) = split_hash_operand(&expr, &probe_rtes) {
                                hash_condition.push(pair);
                            } else {
                                join_filter.push(expr);
                            }
                        }
                        best_plan = Plan::HashJoin(HashJoin {
                            build: Box::new(build.clone()),
                            probe: Box::new(probe.clone()),
                            join_type,
                            hash_condition,
                            join_filter: combine_conjuncts(join_filter),
                            null_aware: false,
                            parallel_aware: false,
                            schema: schema.clone(),
                            stats: NodeStats::new(cost, rows, width),
                        });
                    }
                }

                if self.model.enable_mergejoin && !has_correlated {
                    let merge_keys: Vec<(Expr, Expr)> = node
                        .quals
                        .iter()
                        .filter_map(|qual| merge_pair(qual, &left_rtes, &right_rtes))
                        .collect();
                    if !merge_keys.is_empty() {
                        let left_keys: Vec<PathKey> = merge_keys
                            .iter()
                            .map(|(left_key, _)| PathKey::ascending(left_key.clone()))
                            .collect();
                        let right_keys: Vec<PathKey> = merge_keys
                            .iter()
                            .map(|(_, right_key)| PathKey::ascending(right_key.clone()))
                            .collect();
                        let outer_sorted = match join_type {
                            JoinType::Right => {
                                crate::index::pathkeys_match(&right.pathkeys(), &right_keys)
                            }
                            JoinType::Left | JoinType::Full | JoinType::Inner => {
                                crate::index::pathkeys_match(&left.pathkeys(), &left_keys)
                            }
                            _ => false,
                        };
                        if outer_sorted {
                            let left_sort = pathkey_sort_clauses(&left_keys);
                            let right_sort = pathkey_sort_clauses(&right_keys);
                            let left_plan =
                                if crate::index::pathkeys_match(&left.pathkeys(), &left_keys) {
                                    left.clone()
                                } else {
                                    self.plan_sort(left.clone(), &left_sort)
                                };
                            let right_plan =
                                if crate::index::pathkeys_match(&right.pathkeys(), &right_keys) {
                                    right.clone()
                                } else {
                                    self.plan_sort(right.clone(), &right_sort)
                                };
                            let cost = self.model.merge_join(
                                left_plan.cost(),
                                right_plan.cost(),
                                left_plan.rows(),
                                right_plan.rows(),
                                select,
                                merge_keys.len(),
                            );
                            if cost.total < best_cost.total {
                                let join_filter = combine_conjuncts(
                                    node.quals
                                        .iter()
                                        .filter(|qual| !is_merge_key(qual, &merge_keys))
                                        .cloned()
                                        .collect(),
                                );
                                best_plan = Plan::MergeJoin(MergeJoin {
                                    left: Box::new(left_plan),
                                    right: Box::new(right_plan),
                                    join_type,
                                    merge_clauses: merge_keys,
                                    join_filter,
                                    null_aware: false,
                                    schema,
                                    stats: NodeStats::new(cost, rows, width),
                                });
                            }
                        }
                    }
                }
                best_plan
            }
        }
    }

    fn plan_set_operation(
        &self,
        set_op: &crate::query::SetOperation,
    ) -> Result<Plan, PlannerError> {
        let left = self.plan_select(&set_op.left)?;
        let right = self.plan_select(&set_op.right)?;
        let schema: Vec<PlanColumn> = set_op
            .target_list
            .iter()
            .map(|entry| PlanColumn::new(entry.name.clone(), entry.type_oid()))
            .collect();
        let width = schema_width(&schema).max(1);
        let input_rows = left.rows() + right.rows();
        if set_op.op == crate::query::SetOperationKind::Union && set_op.all {
            let rows = input_rows;
            let cost = Cost::new(
                left.startup_cost(),
                left.total_cost() + right.total_cost() + rows * self.model.cpu_tuple_cost,
            );
            return Ok(Plan::Append(AppendPlan {
                inputs: vec![left, right],
                schema,
                stats: NodeStats::new(cost, rows, width),
            }));
        }
        let rows = match (set_op.op, set_op.all) {
            (crate::query::SetOperationKind::Union, _) => {
                estimate_groups(input_rows, set_op.target_list.len())
            }
            (crate::query::SetOperationKind::Intersect, false) => {
                (left.rows().min(right.rows()) * 0.5).max(0.0)
            }
            (crate::query::SetOperationKind::Intersect, true) => left.rows().min(right.rows()),
            (crate::query::SetOperationKind::Except, false) => (left.rows() * 0.5).max(0.0),
            (crate::query::SetOperationKind::Except, true) => (left.rows() - right.rows()).max(0.0),
        };
        let hash_cost = Cost::new(
            left.startup_cost() + right.startup_cost(),
            left.total_cost()
                + right.total_cost()
                + input_rows * self.model.cpu_operator_cost
                + rows * self.model.cpu_tuple_cost,
        );
        let required: Vec<SortGroupClause> = set_op
            .target_list
            .iter()
            .map(|entry| SortGroupClause {
                expr: entry.expr.clone(),
                ascending: true,
                nulls_first: false,
            })
            .collect();
        let left_sorted = if crate::index::pathkeys_satisfy(&left.pathkeys(), &required) {
            left.clone()
        } else {
            self.plan_sort(left.clone(), &required)
        };
        let right_sorted = if crate::index::pathkeys_satisfy(&right.pathkeys(), &required) {
            right.clone()
        } else {
            self.plan_sort(right.clone(), &required)
        };
        let sorted_cost = Cost::new(
            left_sorted.startup_cost() + right_sorted.startup_cost(),
            left_sorted.total_cost()
                + right_sorted.total_cost()
                + input_rows * self.model.cpu_operator_cost
                + rows * self.model.cpu_tuple_cost,
        );
        let (left, right, cost, strategy, pathkeys) = if sorted_cost.total <= hash_cost.total + 1e-9
        {
            let pathkeys = required
                .iter()
                .map(PathKey::from_sort_clause)
                .collect::<Vec<_>>();
            (
                left_sorted,
                right_sorted,
                sorted_cost,
                SetOpStrategy::Sorted,
                pathkeys,
            )
        } else {
            (left, right, hash_cost, SetOpStrategy::Hash, Vec::new())
        };
        Ok(Plan::SetOp(SetOpPlan {
            op: set_op.op,
            all: set_op.all,
            strategy,
            pathkeys,
            left: Box::new(left),
            right: Box::new(right),
            schema,
            stats: NodeStats::new(cost, rows, width),
        }))
    }

    fn plan_aggregation(&self, plan: Plan, query: &SelectQuery) -> Plan {
        let mut aggregates = Vec::new();
        for entry in &query.target_list {
            entry.expr.collect_aggregates(&mut aggregates);
        }
        if let Some(having) = &query.having {
            having.collect_aggregates(&mut aggregates);
        }

        if query.group_by.is_empty() && aggregates.is_empty() && query.having.is_none() {
            return plan;
        }

        if !query.grouping_sets.is_empty() {
            return self.plan_grouping_sets(plan, query, &aggregates);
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

    /// Plans an explicit list of grouping sets as one aggregate per set,
    /// combined with `Append` when there is more than one set.
    fn plan_grouping_sets(&self, input: Plan, query: &SelectQuery, aggregates: &[Expr]) -> Plan {
        let mut inputs = Vec::with_capacity(query.grouping_sets.len());
        let mut total_rows = 0.0;
        let mut extra_cost = 0.0;
        for set in &query.grouping_sets {
            let ordered: Vec<Expr> = query
                .group_by
                .iter()
                .filter(|expr| set.contains(expr))
                .cloned()
                .collect();
            let groups = if ordered.is_empty() {
                1.0
            } else {
                estimate_groups(input.rows(), ordered.len())
            };
            let cost =
                self.model
                    .hash_aggregate(input.cost(), input.rows(), groups, aggregates.len());
            extra_cost += cost.total - input.cost().total;
            total_rows += groups;
            let mut schema: Vec<PlanColumn> = ordered
                .iter()
                .map(|expr| PlanColumn::new(expr_label(expr), expr.expr_type()))
                .collect();
            for aggregate in aggregates {
                schema.push(PlanColumn::new(
                    expr_label(aggregate),
                    aggregate.expr_type(),
                ));
            }
            let width = schema_width(&schema).max(1);
            inputs.push(Plan::HashAggregate(HashAggregate {
                input: Box::new(input.clone()),
                group_by: ordered,
                aggregates: aggregates.to_vec(),
                schema,
                stats: NodeStats::new(cost, groups, width),
            }));
        }

        let mut plan = if inputs.len() == 1 {
            inputs.remove(0)
        } else {
            let mut schema: Vec<PlanColumn> = query
                .group_by
                .iter()
                .map(|expr| PlanColumn::new(expr_label(expr), expr.expr_type()))
                .collect();
            for aggregate in aggregates {
                schema.push(PlanColumn::new(
                    expr_label(aggregate),
                    aggregate.expr_type(),
                ));
            }
            let width = schema_width(&schema).max(1);
            let cost = Cost::new(input.cost().startup, input.cost().total + extra_cost);
            Plan::Append(AppendPlan {
                inputs,
                schema,
                stats: NodeStats::new(cost, total_rows, width),
            })
        };

        let set_masks: Vec<u32> = query
            .grouping_sets
            .iter()
            .map(|set| grouping_mask(&query.group_by, set))
            .collect();
        let mut schema = plan.schema().to_vec();
        schema.push(PlanColumn::new("grouping", OID_INT4));
        let width = schema_width(&schema).max(1);
        let rows = plan.rows();
        let cost = Cost::new(
            plan.startup_cost(),
            plan.total_cost() + rows * self.model.cpu_operator_cost,
        );
        plan = Plan::Grouping(GroupingPlan {
            input: Box::new(plan),
            group_by: query.group_by.clone(),
            set_masks,
            aggregates: aggregates.to_vec(),
            schema,
            stats: NodeStats::new(cost, rows, width),
        });

        if let Some(having) = &query.having {
            plan = apply_filters(plan, vec![having.clone()], &self.model);
        }
        plan
    }

    fn plan_windows(&self, mut plan: Plan, windows: &[WindowFuncExpr]) -> Plan {
        if windows.is_empty() {
            return plan;
        }
        let mut groups: Vec<WindowGroup> = Vec::new();
        for window in windows {
            if let Some(group) = groups.iter_mut().find(|group| {
                group.partition_by == window.partition_by
                    && group.order_by == window.order_by
                    && group.frame == window.frame
            }) {
                group.functions.push(window.clone());
            } else {
                groups.push(WindowGroup {
                    partition_by: window.partition_by.clone(),
                    order_by: window.order_by.clone(),
                    frame: window.frame.clone(),
                    functions: vec![window.clone()],
                });
            }
        }

        for WindowGroup {
            partition_by,
            order_by,
            frame,
            functions,
        } in groups
        {
            let mut sort_keys: Vec<SortGroupClause> = partition_by
                .iter()
                .map(|expr| SortGroupClause {
                    expr: expr.clone(),
                    ascending: true,
                    nulls_first: false,
                })
                .collect();
            sort_keys.extend(order_by.clone());
            if !sort_keys.is_empty()
                && !crate::index::pathkeys_satisfy(&plan.pathkeys(), &sort_keys)
            {
                plan = self.plan_sort(plan, &sort_keys);
            }

            let mut schema = plan.schema().to_vec();
            let mut planned_functions = Vec::with_capacity(functions.len());
            for function in &functions {
                schema.push(PlanColumn::new(&function.name, function.result_type));
                planned_functions.push(WindowFuncPlan {
                    name: function.name.clone(),
                    args: function.args.clone(),
                    filter: function.filter.clone(),
                    star: function.star,
                    frame: function.frame.clone(),
                    frame_descriptor: crate::query::FrameDescriptor::compile(
                        &function.frame,
                        !function.order_by.is_empty(),
                    ),
                    result_type: function.result_type,
                });
            }
            let width = schema_width(&schema).max(1);
            let rows = plan.rows();
            let cost = self.model.window_agg(
                plan.cost(),
                rows,
                planned_functions.len(),
                frame_cost_factor(&frame),
            );
            plan = Plan::WindowAgg(WindowAggPlan {
                input: Box::new(plan),
                partition_by,
                order_by,
                functions: planned_functions,
                schema,
                stats: NodeStats::new(cost, rows, width),
            });
        }
        plan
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

    fn plan_unique(&self, plan: Plan, keys: &[crate::query::SortGroupClause]) -> Plan {
        let rows = estimate_groups(plan.rows(), keys.len());
        let cost = Cost::new(
            plan.startup_cost(),
            plan.total_cost() + plan.rows() * self.model.cpu_operator_cost,
        );
        let schema = plan.schema().to_vec();
        let width = plan.width();
        Plan::Unique(Unique {
            input: Box::new(plan),
            keys: keys.to_vec(),
            schema,
            stats: NodeStats::new(cost, rows, width),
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
            on_conflict: query.on_conflict.clone(),
            returning: query.returning.clone(),
            stats: NodeStats::new(cost, rows, width),
        }))
    }

    fn plan_update(&self, query: &UpdateQuery) -> Result<Plan, PlannerError> {
        let input = self.plan_from_where(
            &query.rtable,
            &query.jointree,
            &query.where_clause,
            None,
            None,
        )?;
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
        let input = self.plan_from_where(
            &query.rtable,
            &query.jointree,
            &query.where_clause,
            None,
            None,
        )?;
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

    fn plan_merge(&self, query: &MergeQuery) -> Result<Plan, PlannerError> {
        let input = self.plan_from_where(&query.rtable, &query.jointree, &None, None, None)?;
        let target_rows = self.relation_stats(&query.target).tuples;
        let rows = input.rows().max(target_rows);
        let action_cost = query.whens.len().max(1) as f64;
        let cost = Cost::new(
            input.startup_cost(),
            input.total_cost()
                + rows * (self.model.cpu_tuple_cost + self.model.cpu_operator_cost * action_cost),
        );
        let schema: Vec<PlanColumn> = if query.returning.is_empty() {
            query
                .target
                .columns
                .iter()
                .map(|column| PlanColumn::new(&column.name, column.type_oid))
                .collect()
        } else {
            query
                .returning
                .iter()
                .map(|entry| PlanColumn::new(entry.name.clone(), entry.type_oid()))
                .collect()
        };
        let width = schema_width(&schema).max(1);
        Ok(Plan::Merge(MergePlan {
            relation_name: query.target.relation_name.clone(),
            relation_oid: query.target.relation_oid,
            input: Box::new(input),
            on: query.on.clone(),
            whens: query.whens.clone(),
            returning: query.returning.clone(),
            schema,
            stats: NodeStats::new(cost, rows, width),
        }))
    }

    fn plan_create_table(
        &self,
        query: &crate::query::CreateTableQuery,
    ) -> Result<Plan, PlannerError> {
        let columns: Vec<PlanColumn> = query
            .columns
            .iter()
            .map(|column| PlanColumn::new(&column.name, column.type_oid))
            .collect();
        let width = schema_width(&columns).max(1);
        Ok(Plan::CreateTable(crate::plan::CreateTablePlan {
            relation_name: query.relation_name.clone(),
            namespace_name: query.namespace_name.clone(),
            access_method: query.access_method.clone(),
            columns,
            stats: NodeStats::new(Cost::ZERO, 0.0, width),
        }))
    }

    fn plan_create_schema(
        &self,
        query: &crate::query::CreateSchemaQuery,
    ) -> Result<Plan, PlannerError> {
        Ok(Plan::CreateSchema(crate::plan::CreateSchemaPlan {
            name: query.name.clone(),
            if_not_exists: query.if_not_exists,
            authorization: query.authorization.clone(),
            stats: NodeStats::new(Cost::ZERO, 0.0, 0),
        }))
    }

    fn plan_create_view(
        &self,
        query: &crate::query::CreateViewQuery,
    ) -> Result<Plan, PlannerError> {
        let schema = query
            .query
            .target_list
            .iter()
            .map(|entry| PlanColumn::new(entry.name.clone(), entry.type_oid()))
            .collect::<Vec<_>>();
        let width = schema_width(&schema).max(1);
        Ok(Plan::CreateView(crate::plan::CreateViewPlan {
            name: query.name.clone(),
            namespace_name: query.namespace_name.clone(),
            or_replace: query.or_replace,
            query: query.query.clone(),
            schema,
            stats: NodeStats::new(Cost::ZERO, 0.0, width),
        }))
    }

    fn plan_create_index(
        &self,
        query: &crate::query::CreateIndexQuery,
    ) -> Result<Plan, PlannerError> {
        let columns = query
            .columns
            .iter()
            .map(|column| column.name.clone())
            .collect::<Vec<_>>();
        let width = columns.len().max(1) as u32 * 8;
        Ok(Plan::CreateIndex(crate::plan::CreateIndexPlan {
            name: query.name.clone(),
            relation_name: query.relation.relation_name.clone(),
            relation_oid: query.relation.relation_oid,
            unique: query.unique,
            concurrent: query.concurrent,
            if_not_exists: query.if_not_exists,
            access_method: query.access_method.clone(),
            columns,
            has_predicate: query.predicate.is_some(),
            stats: NodeStats::new(Cost::ZERO, 0.0, width),
        }))
    }

    fn plan_create_sequence(
        &self,
        query: &crate::query::CreateSequenceQuery,
    ) -> Result<Plan, PlannerError> {
        Ok(Plan::CreateSequence(crate::plan::CreateSequencePlan {
            name: query.name.clone(),
            namespace_name: query.namespace_name.clone(),
            if_not_exists: query.if_not_exists,
            temporary: query.temporary,
            stats: NodeStats::new(Cost::ZERO, 0.0, 0),
        }))
    }

    fn plan_create_type(
        &self,
        query: &crate::query::CreateTypeQuery,
    ) -> Result<Plan, PlannerError> {
        Ok(Plan::CreateType(crate::plan::CreateTypePlan {
            name: query.name.clone(),
            namespace_name: query.namespace_name.clone(),
            labels: query.labels.clone(),
            stats: NodeStats::new(Cost::ZERO, 0.0, 0),
        }))
    }

    fn plan_create_domain(
        &self,
        query: &crate::query::CreateDomainQuery,
    ) -> Result<Plan, PlannerError> {
        Ok(Plan::CreateDomain(crate::plan::CreateDomainPlan {
            name: query.name.clone(),
            namespace_name: query.namespace_name.clone(),
            base_type_oid: query.base_type_oid,
            stats: NodeStats::new(Cost::ZERO, 0.0, 0),
        }))
    }

    fn plan_drop_object(
        &self,
        query: &crate::query::DropObjectQuery,
    ) -> Result<Plan, PlannerError> {
        let names = query
            .names
            .iter()
            .map(|target| {
                if let Some(schema) = &target.namespace_name {
                    format!("{schema}.{}", target.name)
                } else {
                    target.name.clone()
                }
            })
            .collect::<Vec<_>>();
        Ok(Plan::DropObject(crate::plan::DropObjectPlan {
            kind: query.kind,
            if_exists: query.if_exists,
            names,
            cascade: query.cascade,
            stats: NodeStats::new(Cost::ZERO, 0.0, 0),
        }))
    }

    fn plan_truncate(&self, query: &crate::query::TruncateQuery) -> Result<Plan, PlannerError> {
        let relation_names = query
            .targets
            .iter()
            .map(|target| target.relation.relation_name.clone())
            .collect::<Vec<_>>();
        let relation_oids = query
            .targets
            .iter()
            .map(|target| target.relation.relation_oid)
            .collect::<Vec<_>>();
        Ok(Plan::Truncate(crate::plan::TruncatePlan {
            relation_names,
            relation_oids,
            cascade: query.cascade,
            restart_identity: query.restart_identity,
            stats: NodeStats::new(Cost::ZERO, 0.0, 0),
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

/// Window functions that share partition keys, ordering and frame.
struct WindowGroup {
    partition_by: Vec<Expr>,
    order_by: Vec<SortGroupClause>,
    frame: WindowFrame,
    functions: Vec<WindowFuncExpr>,
}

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

/// Access paths keyed by RTE index. Each plan is taken exactly once while the
/// join tree is assembled. A compact vector avoids the large inline nodes a
/// `BTreeMap<usize, Plan>` would allocate for the oversized [`Plan`] values.
type ScanMap = Vec<(usize, Option<Plan>)>;

/// Removes and returns the scan for `rte_index`, if still present.
fn take_scan(scans: &mut ScanMap, rte_index: usize) -> Option<Plan> {
    scans
        .iter_mut()
        .find(|(index, _)| *index == rte_index)
        .and_then(|(_, plan)| plan.take())
}

struct Relation<'a> {
    rte_index: usize,
    plan: &'a Plan,
}

#[derive(Clone)]
struct DpEntry {
    cost: Cost,
    rows: f64,
    width: u32,
    pathkeys: Vec<PathKey>,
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

#[derive(Clone)]
enum JoinMethod {
    Hash {
        build_left: bool,
        parallel_workers: usize,
    },
    Merge {
        keys: Vec<(Expr, Expr)>,
    },
    NestedLoop,
}

/// Maximum number of distinct-pathkey entries kept per relation set.
const MAX_DP_ENTRIES_PER_SET: usize = 4;

fn consider(
    best: &mut Option<(Cost, JoinMethod, Vec<PathKey>)>,
    cost: Cost,
    method: JoinMethod,
    pathkeys: Vec<PathKey>,
) {
    if best
        .as_ref()
        .is_none_or(|(current, _, _)| cost.total < current.total - 1e-9)
    {
        *best = Some((cost, method, pathkeys));
    }
}

/// Prunes a relation set's candidate paths: for each produced ordering keep
/// only the cheapest, then cap the list at [`MAX_DP_ENTRIES_PER_SET`].
fn prune_entries(mut entries: Vec<DpEntry>) -> Vec<DpEntry> {
    let mut pruned: Vec<DpEntry> = Vec::new();
    for entry in entries.drain(..) {
        if let Some(existing) = pruned
            .iter_mut()
            .find(|existing| existing.pathkeys == entry.pathkeys)
        {
            if is_better(&entry, Some(existing)) {
                *existing = entry;
            }
        } else {
            pruned.push(entry);
        }
    }
    pruned.sort_by(|left, right| {
        left.cost
            .total
            .total_cmp(&right.cost.total)
            .then_with(|| left.rows.total_cmp(&right.rows))
    });
    pruned.truncate(MAX_DP_ENTRIES_PER_SET);
    pruned
}

/// Extracts a merge key pair `(left key, right key)` from an equality that
/// spans the two sides.
fn merge_pair(
    expr: &Expr,
    left: &BTreeSet<usize>,
    right: &BTreeSet<usize>,
) -> Option<(Expr, Expr)> {
    let Expr::Op {
        op: OpKind::Eq,
        left: expr_left,
        right: expr_right,
        ..
    } = expr
    else {
        return None;
    };
    let left_refs = expr_left.referenced_rtes();
    let right_refs = expr_right.referenced_rtes();
    let left_on_left = left_refs.iter().all(|index| left.contains(index));
    let right_on_right = right_refs.iter().all(|index| right.contains(index));
    if left_on_left && right_on_right {
        return Some(((**expr_left).clone(), (**expr_right).clone()));
    }
    let left_on_right = left_refs.iter().all(|index| right.contains(index));
    let right_on_left = right_refs.iter().all(|index| left.contains(index));
    if left_on_right && right_on_left {
        return Some(((**expr_right).clone(), (**expr_left).clone()));
    }
    None
}

fn pathkey_sort_clauses(keys: &[PathKey]) -> Vec<SortGroupClause> {
    keys.iter()
        .map(|key| SortGroupClause {
            expr: key.expr.clone(),
            ascending: key.ascending,
            nulls_first: key.nulls_first,
        })
        .collect()
}

fn is_merge_key(expr: &Expr, keys: &[(Expr, Expr)]) -> bool {
    let Expr::Op {
        op: OpKind::Eq,
        left,
        right,
        ..
    } = expr
    else {
        return false;
    };
    keys.iter().any(|(key_left, key_right)| {
        (left.as_ref() == key_left && right.as_ref() == key_right)
            || (left.as_ref() == key_right && right.as_ref() == key_left)
    })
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

fn mask_rtes(mask: usize, relations: &[Relation<'_>]) -> BTreeSet<usize> {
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
        Plan::IndexScan(scan) => {
            out.insert(scan.rte_index);
        }
        Plan::IndexOnlyScan(scan) => {
            out.insert(scan.rte_index);
        }
        Plan::BitmapIndexScan(_) => {}
        Plan::BitmapHeapScan(node) => {
            collect_plan_rtes(&node.input, out);
        }
        Plan::SubqueryScan(node) => collect_plan_rtes(&node.subplan, out),
        Plan::Unique(node) => collect_plan_rtes(&node.input, out),
        Plan::SetOp(node) => {
            collect_plan_rtes(&node.left, out);
            collect_plan_rtes(&node.right, out);
        }
        Plan::Append(node) => {
            for input in &node.inputs {
                collect_plan_rtes(input, out);
            }
        }
        Plan::SubPlan(node) => {
            collect_plan_rtes(&node.subplan, out);
            collect_plan_rtes(&node.parent, out);
        }
        Plan::InitPlan(node) => {
            collect_plan_rtes(&node.subplan, out);
            collect_plan_rtes(&node.parent, out);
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
        Plan::MergeJoin(node) => {
            collect_plan_rtes(&node.left, out);
            collect_plan_rtes(&node.right, out);
        }
        Plan::Gather(node) => collect_plan_rtes(&node.input, out),
        Plan::HashAggregate(node) => collect_plan_rtes(&node.input, out),
        Plan::Grouping(node) => collect_plan_rtes(&node.input, out),
        Plan::CteScan(node) => collect_plan_rtes(&node.subplan, out),
        Plan::WorkTableScan(_) => {}
        Plan::RecursiveUnion(node) => {
            collect_plan_rtes(&node.seed, out);
            collect_plan_rtes(&node.working_table, out);
            collect_plan_rtes(&node.recursive_term, out);
        }
        Plan::WindowAgg(node) => collect_plan_rtes(&node.input, out),
        Plan::CreateTable(_)
        | Plan::CreateSchema(_)
        | Plan::CreateView(_)
        | Plan::CreateIndex(_)
        | Plan::CreateSequence(_)
        | Plan::CreateType(_)
        | Plan::CreateDomain(_)
        | Plan::DropObject(_)
        | Plan::Truncate(_) => {}
        Plan::Insert(node) => collect_plan_rtes(&node.source, out),
        Plan::Update(node) => collect_plan_rtes(&node.input, out),
        Plan::Delete(node) => collect_plan_rtes(&node.input, out),
        Plan::Merge(node) => collect_plan_rtes(&node.input, out),
        Plan::FunctionScan(node) => {
            out.insert(node.rte_index);
        }
        Plan::Result(_) | Plan::Values(_) => {}
    }
}

/// Sort keys for `DISTINCT ON`: the query's `ORDER BY` when present (which
/// analysis has already validated to start with the `DISTINCT ON`
/// expressions), otherwise the `DISTINCT ON` expressions in ascending order.
fn distinct_sort_keys(query: &SelectQuery) -> Vec<crate::query::SortGroupClause> {
    if !query.sort_clause.is_empty() {
        return query.sort_clause.clone();
    }
    query
        .distinct_on
        .iter()
        .map(|expr| crate::query::SortGroupClause {
            expr: expr.clone(),
            ascending: true,
            nulls_first: false,
        })
        .collect()
}

const DISABLE_PATH_COST: f64 = 1.0e10;

/// Cost of a path including the sort it would still need to satisfy
/// `required`.
fn effective_cost(
    model: &CostModel,
    cost: Cost,
    rows: f64,
    width: u32,
    pathkeys: &[PathKey],
    required: Option<&[SortGroupClause]>,
) -> f64 {
    match required {
        Some(sort) if !sort.is_empty() && !crate::index::pathkeys_satisfy(pathkeys, sort) => {
            model.sort(cost, rows, width).total
        }
        _ => cost.total,
    }
}

/// Bitmask of aggregated-away grouping columns for one grouping set.
///
/// The first `group_by` expression is the most significant bit, matching
/// PostgreSQL's `GROUPING(a, b)` numbering.
fn grouping_mask(group_by: &[Expr], set: &[Expr]) -> u32 {
    let mut mask = 0u32;
    for (index, expr) in group_by.iter().enumerate() {
        if set.contains(expr) {
            continue;
        }
        let shift = group_by.len().saturating_sub(1 + index);
        if shift < 32 {
            mask |= 1 << shift;
        }
    }
    mask
}

/// Columns referenced by a query, as `(range-table index, attribute number)`.
/// Every window function in the query's select list, `ORDER BY` and
/// `DISTINCT ON` expressions, without duplicates.
fn collect_window_functions(query: &SelectQuery) -> Vec<WindowFuncExpr> {
    let mut windows = Vec::new();
    for entry in &query.target_list {
        entry.expr.collect_windows(&mut windows);
    }
    for clause in &query.sort_clause {
        clause.expr.collect_windows(&mut windows);
    }
    for expr in &query.distinct_on {
        expr.collect_windows(&mut windows);
    }
    windows
}

/// Rough per-row cost factor for a window frame.
fn frame_cost_factor(frame: &WindowFrame) -> f64 {
    let mode = match frame.mode {
        WindowFrameMode::Rows => 1.0,
        WindowFrameMode::Range => 2.0,
        WindowFrameMode::Groups => 2.5,
    };
    let exclusion = if frame.exclusion == WindowFrameExclusion::NoOthers {
        0.0
    } else {
        0.5
    };
    mode + exclusion
}

/// Returns `true` when a range-table entry is a subquery that references an
/// enclosing query level (a correlated `LATERAL` subquery or a correlated
/// `FROM` subquery in a subplan).
fn rte_is_correlated(rte: &RangeTblEntry) -> bool {
    rte.function.is_some()
        || rte
            .subquery
            .as_deref()
            .is_some_and(|subquery| subquery_correlation(subquery).0)
}

/// Returns the level-1 outer variables referenced by a `FROM` function scan.
fn from_function_params(function: &FromFunction) -> Vec<Var> {
    let mut vars = Vec::new();
    for call in &function.functions {
        for arg in &call.args {
            arg.collect_vars(&mut vars);
        }
        if let Some(record) = &call.record {
            if let Some(base) = &record.base {
                base.collect_vars(&mut vars);
            }
            record.json.collect_vars(&mut vars);
        }
    }
    let mut params: Vec<Var> = vars
        .into_iter()
        .filter(|var| var.varlevelsup == 1)
        .collect();
    params.sort_by_key(|var| (var.varno, var.varattno));
    params.dedup_by_key(|var| (var.varno, var.varattno));
    params
}

/// Returns `true` when a plan contains a correlated subquery scan.
fn plan_has_correlated_subquery(plan: &Plan) -> bool {
    if let Plan::SubqueryScan(node) = plan
        && node.correlated
    {
        return true;
    }
    plan.children()
        .iter()
        .any(|child| plan_has_correlated_subquery(child))
}

fn sort_keys_in_target_list(
    target_list: &[TargetEntry],
    sort_keys: &[crate::query::SortGroupClause],
) -> bool {
    sort_keys
        .iter()
        .all(|key| target_list.iter().any(|entry| entry.expr == key.expr))
}

fn needed_columns(query: &SelectQuery) -> BTreeSet<(usize, i16)> {
    let mut keys = Vec::new();
    for entry in &query.target_list {
        entry.expr.collect_column_keys(&mut keys);
    }
    if let Some(where_clause) = &query.where_clause {
        where_clause.collect_column_keys(&mut keys);
    }
    for expr in &query.group_by {
        expr.collect_column_keys(&mut keys);
    }
    if let Some(having) = &query.having {
        having.collect_column_keys(&mut keys);
    }
    for clause in &query.sort_clause {
        clause.expr.collect_column_keys(&mut keys);
    }
    for expr in &query.distinct_on {
        expr.collect_column_keys(&mut keys);
    }
    if let Some(rows) = &query.values {
        for row in rows {
            for expr in row {
                expr.collect_column_keys(&mut keys);
            }
        }
    }
    keys.into_iter().collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IndexOpClass {
    Equality,
    Range,
}

/// One index column after resolving expression text against the relation.
#[derive(Clone)]
enum ResolvedIndexColumn {
    Column {
        attnum: i16,
        name: String,
        type_oid: u32,
    },
    Expression(Expr),
}

/// An index whose raw catalog metadata has been resolved.
struct ResolvedIndex {
    columns: Vec<ResolvedIndexColumn>,
    predicate: Option<Expr>,
}

impl ResolvedIndex {
    /// The expression an index column orders by.
    fn pathkey_expr(&self, position: usize, rte_index: usize, relation: &str) -> Option<Expr> {
        self.columns.get(position).map(|column| match column {
            ResolvedIndexColumn::Column {
                attnum,
                name,
                type_oid,
            } => Expr::Var(Var {
                varno: rte_index,
                varattno: *attnum,
                relation: relation.to_owned(),
                name: name.clone(),
                var_type: *type_oid,
                varlevelsup: 0,
            }),
            ResolvedIndexColumn::Expression(expr) => expr.clone(),
        })
    }
}

impl Planner<'_> {
    /// Resolves an index's expression columns and partial predicate against
    /// one range-table entry. Returns `None` when the catalog text cannot be
    /// analyzed, so the index is simply not considered.
    fn resolve_index(&self, rte: &RangeTblEntry, index: &IndexDescriptor) -> Option<ResolvedIndex> {
        let mut columns = Vec::with_capacity(index.columns.len());
        for column in &index.columns {
            match &column.expression {
                Some(text) => {
                    let expr =
                        crate::analyze::analyze_index_expression(self.catalog, rte, text).ok()?;
                    columns.push(ResolvedIndexColumn::Expression(expr));
                }
                None => columns.push(ResolvedIndexColumn::Column {
                    attnum: column.attnum,
                    name: column.name.clone(),
                    type_oid: column.type_oid,
                }),
            }
        }
        let predicate = match &index.predicate {
            Some(text) => {
                Some(crate::analyze::analyze_index_expression(self.catalog, rte, text).ok()?)
            }
            None => None,
        };
        Some(ResolvedIndex { columns, predicate })
    }
}

struct IndexMatch {
    conditions: Vec<Expr>,
    used: Vec<usize>,
    equality_prefix: usize,
    selectivity: f64,
}

/// The key domain of a GIN-indexed column.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GinIndexKind {
    Array,
    Jsonb,
    Text,
}

/// Maps an indexed column type to its default GIN operator class domain.
fn gin_index_kind(type_oid: u32) -> Option<GinIndexKind> {
    if type_oid == OID_JSONB {
        Some(GinIndexKind::Jsonb)
    } else if matches!(type_oid, OID_TEXT | OID_VARCHAR | OID_BPCHAR | OID_NAME) {
        Some(GinIndexKind::Text)
    } else if rusty_types::typeio::array_element_oid(type_oid).is_some() {
        Some(GinIndexKind::Array)
    } else {
        None
    }
}

/// Matches `filters` against the leading column of a GIN index.
///
/// GIN supports the containment, overlap, existence and equality operators of
/// each operator class. Only the leading index column is used, matching the
/// bitmap search built by the executor.
fn match_gin_index(
    index: &ResolvedIndex,
    rte_index: usize,
    filters: &[Expr],
) -> Option<IndexMatch> {
    let column = index.columns.first()?;
    let ResolvedIndexColumn::Column { attnum, type_oid, .. } = column else {
        return None;
    };
    let kind = gin_index_kind(*type_oid)?;
    let mut used = Vec::new();
    let mut conditions = Vec::new();
    let mut selectivity = 1.0;
    for (position, filter) in filters.iter().enumerate() {
        if gin_filter_matches(filter, rte_index, *attnum, kind) {
            used.push(position);
            conditions.push(filter.clone());
            selectivity *= crate::cost::DEFAULT_EQ_SEL;
        }
    }
    if conditions.is_empty() {
        None
    } else {
        Some(IndexMatch {
            conditions,
            used,
            equality_prefix: 0,
            selectivity: crate::cost::clamp_selectivity(selectivity),
        })
    }
}

/// Returns whether `expr` is a constant-like operand.
fn gin_operand_is_constant(expr: &Expr) -> bool {
    expr.referenced_rtes().is_empty()
}

/// Returns whether `expr` references exactly the indexed column.
fn gin_operand_is_column(expr: &Expr, rte_index: usize, attnum: i16) -> bool {
    matches!(
        expr,
        Expr::Var(var)
            if var.varlevelsup == 0 && var.varno == rte_index && var.varattno == attnum
    )
}

/// Returns whether `expr` is a GIN-indexable predicate on `attnum`.
fn gin_filter_matches(
    expr: &Expr,
    rte_index: usize,
    attnum: i16,
    kind: GinIndexKind,
) -> bool {
    let column_or_constant = |left: &Expr, right: &Expr| {
        (gin_operand_is_column(left, rte_index, attnum) && gin_operand_is_constant(right))
            || (gin_operand_is_constant(left) && gin_operand_is_column(right, rte_index, attnum))
    };
    match expr {
        Expr::Op {
            op: OpKind::Eq,
            left,
            right,
            ..
        } => column_or_constant(left, right),
        Expr::Func { name, args, .. } if args.len() == 2 => match kind {
            GinIndexKind::Array => match name.as_str() {
                "@>" | "<@" | "&&" => column_or_constant(&args[0], &args[1]),
                _ => false,
            },
            GinIndexKind::Jsonb => match name.as_str() {
                "@>" | "<@" => column_or_constant(&args[0], &args[1]),
                "?" | "?|" | "?&" => {
                    gin_operand_is_column(&args[0], rte_index, attnum)
                        && gin_operand_is_constant(&args[1])
                }
                _ => false,
            },
            GinIndexKind::Text => false,
        },
        _ => false,
    }
}

/// Matches `filters` against the leading columns of `index`.
///
/// Equality conditions are consumed first, then `IN` lists, then one range
/// condition; matching stops at the first column without a condition.
/// Expression columns are matched structurally against analyzed expressions,
/// so the same coercion rules have already been applied to both sides.
fn match_index<F>(
    index: &ResolvedIndex,
    rte_index: usize,
    filters: &[Expr],
    condition_selectivity: &F,
) -> Option<IndexMatch>
where
    F: Fn(&Expr) -> f64,
{
    let mut used = Vec::new();
    let mut conditions = Vec::new();
    let mut selectivity = 1.0;
    let mut equality_prefix = 0;
    let matched_selectivity = |expr: &Expr| match expr {
        Expr::Op { .. } | Expr::InList { .. } => condition_selectivity(expr),
        _ => crate::cost::DEFAULT_EQ_SEL,
    };

    for column in &index.columns {
        if let Some(found) =
            find_index_filter(filters, &used, rte_index, column, IndexOpClass::Equality)
        {
            used.push(found);
            conditions.push(filters[found].clone());
            selectivity *= matched_selectivity(&filters[found]);
            equality_prefix += 1;
            continue;
        }
        if let Some(found) = find_exact_match(filters, &used, column) {
            used.push(found);
            conditions.push(filters[found].clone());
            selectivity *= matched_selectivity(&filters[found]);
            equality_prefix += 1;
            continue;
        }
        if let Some((found, _)) = find_in_list(filters, &used, rte_index, column) {
            used.push(found);
            conditions.push(filters[found].clone());
            selectivity *= matched_selectivity(&filters[found]);
            equality_prefix += 1;
            continue;
        }
        if let Some(found) =
            find_index_filter(filters, &used, rte_index, column, IndexOpClass::Range)
        {
            used.push(found);
            conditions.push(filters[found].clone());
            selectivity *= matched_selectivity(&filters[found]);
            break;
        }
        break;
    }

    if conditions.is_empty() {
        None
    } else {
        Some(IndexMatch {
            conditions,
            used,
            equality_prefix,
            selectivity: crate::cost::clamp_selectivity(selectivity),
        })
    }
}

/// Matches an index that orders by exactly the required sort keys, without
/// consuming any filter. The scan reads the whole index.
fn match_order_only(
    index: &ResolvedIndex,
    rte_index: usize,
    relation: &str,
    required: &[SortGroupClause],
) -> Option<IndexMatch> {
    if required.is_empty() {
        return None;
    }
    let pathkeys: Vec<PathKey> = (0..index.columns.len())
        .filter_map(|position| index.pathkey_expr(position, rte_index, relation))
        .map(PathKey::ascending)
        .collect();
    if crate::index::pathkeys_satisfy(&pathkeys, required) {
        Some(IndexMatch {
            conditions: Vec::new(),
            used: Vec::new(),
            equality_prefix: 0,
            selectivity: 1.0,
        })
    } else {
        None
    }
}

/// Pathkeys produced by an index scan whose first `start` columns are pinned
/// by equality conditions.
fn resolved_pathkeys(
    index: &ResolvedIndex,
    rte_index: usize,
    relation: &str,
    start: usize,
) -> Vec<PathKey> {
    (start..index.columns.len())
        .filter_map(|position| index.pathkey_expr(position, rte_index, relation))
        .map(PathKey::ascending)
        .collect()
}

fn find_index_filter(
    filters: &[Expr],
    used: &[usize],
    rte_index: usize,
    column: &ResolvedIndexColumn,
    class: IndexOpClass,
) -> Option<usize> {
    filters
        .iter()
        .enumerate()
        .find(|(position, expr)| {
            !used.contains(position) && index_condition_matches(expr, rte_index, column, class)
        })
        .map(|(position, _)| position)
}

fn find_exact_match(
    filters: &[Expr],
    used: &[usize],
    column: &ResolvedIndexColumn,
) -> Option<usize> {
    let ResolvedIndexColumn::Expression(expr) = column else {
        return None;
    };
    filters
        .iter()
        .enumerate()
        .find(|(position, filter)| !used.contains(position) && *filter == expr)
        .map(|(position, _)| position)
}

fn index_condition_matches(
    expr: &Expr,
    rte_index: usize,
    column: &ResolvedIndexColumn,
    class: IndexOpClass,
) -> bool {
    match expr {
        Expr::Op {
            op, left, right, ..
        } => {
            let operator_ok = match class {
                IndexOpClass::Equality => *op == OpKind::Eq,
                IndexOpClass::Range => {
                    matches!(op, OpKind::Lt | OpKind::LtEq | OpKind::Gt | OpKind::GtEq)
                }
            };
            operator_ok
                && ((column_side_matches(left, rte_index, column) && is_constant_like(right))
                    || (column_side_matches(right, rte_index, column) && is_constant_like(left)))
        }
        Expr::Between {
            expr: target,
            low,
            high,
            negated: false,
            ..
        } => {
            class == IndexOpClass::Range
                && column_side_matches(target, rte_index, column)
                && is_constant_like(low)
                && is_constant_like(high)
        }
        _ => false,
    }
}

fn column_side_matches(expr: &Expr, rte_index: usize, column: &ResolvedIndexColumn) -> bool {
    match column {
        ResolvedIndexColumn::Column { attnum, .. } => is_column(expr, rte_index, *attnum),
        ResolvedIndexColumn::Expression(index_expr) => expr == index_expr,
    }
}

fn find_in_list(
    filters: &[Expr],
    used: &[usize],
    rte_index: usize,
    column: &ResolvedIndexColumn,
) -> Option<(usize, usize)> {
    filters.iter().enumerate().find_map(|(position, expr)| {
        if used.contains(&position) {
            return None;
        }
        match expr {
            Expr::InList { expr, list, .. }
                if column_side_matches(expr, rte_index, column) && !list.is_empty() =>
            {
                Some((position, list.len()))
            }
            _ => None,
        }
    })
}

/// Returns `true` for a literal `NULL` constant, possibly wrapped in casts.
fn is_null_const(expr: &Expr) -> bool {
    match expr {
        Expr::Const(Const {
            value: ConstValue::Null,
            ..
        }) => true,
        Expr::Cast { expr, .. } => is_null_const(expr),
        _ => false,
    }
}

fn is_column(expr: &Expr, rte_index: usize, attnum: i16) -> bool {
    matches!(
        expr,
        Expr::Var(var) if var.varlevelsup == 0 && var.varno == rte_index && var.varattno == attnum
    )
}

/// A condition operand usable as an index key: it must not depend on any
/// relation (a constant, parameter or immutable expression).
fn is_constant_like(expr: &Expr) -> bool {
    expr.referenced_rtes().is_empty()
}

fn index_covers(
    needed: Option<&BTreeSet<(usize, i16)>>,
    rte_index: usize,
    index: &ResolvedIndex,
) -> bool {
    let Some(needed) = needed else {
        return false;
    };
    needed
        .iter()
        .filter(|(rte, _)| *rte == rte_index)
        .all(|(_, attnum)| {
            index.columns.iter().any(|column| {
                matches!(column, ResolvedIndexColumn::Column { attnum: indexed, .. } if indexed == attnum)
            })
        })
}

/// Returns `true` when the conjunction of `filters` provably implies
/// `predicate`.
///
/// The implication check is deliberately conservative and purely syntactic:
///
/// * `AND` may be satisfied piecewise, an `OR` must be implied branch by
///   branch, and a query `OR` implies a predicate only when every branch does;
/// * equal comparisons imply themselves and `IS NOT NULL` on the same
///   operand; `>` implies `>=` and `<` implies `<=`;
/// * `IS NULL`/`IS NOT NULL` imply themselves;
/// * no arithmetic, constant-range evaluation, transitive closure or
///   cross-column reasoning is performed.
fn conjuncts_imply(filters: &[Expr], predicate: &Expr) -> bool {
    match combine_conjuncts(filters.to_vec()) {
        Some(combined) => implies(&combined, predicate),
        None => matches!(
            predicate,
            Expr::Const(Const {
                value: ConstValue::Boolean(true),
                ..
            })
        ),
    }
}

fn implies(query: &Expr, required: &Expr) -> bool {
    if query == required {
        return true;
    }
    match required {
        Expr::Bool {
            op: BoolOp::And,
            args,
        } => args.iter().all(|arg| implies(query, arg)),
        Expr::Bool {
            op: BoolOp::Or,
            args,
        } => args.iter().any(|arg| implies(query, arg)),
        _ => match query {
            Expr::Bool {
                op: BoolOp::And,
                args,
            } => args.iter().any(|arg| implies(arg, required)),
            Expr::Bool {
                op: BoolOp::Or,
                args,
            } => !args.is_empty() && args.iter().all(|arg| implies(arg, required)),
            _ => implies_atom(query, required),
        },
    }
}

fn implies_atom(query: &Expr, required: &Expr) -> bool {
    match (query, required) {
        (
            Expr::Op {
                op: query_op,
                left: query_left,
                right: query_right,
                ..
            },
            Expr::Op {
                op: required_op,
                left: required_left,
                right: required_right,
                ..
            },
        ) => {
            let same_operands = (query_left == required_left && query_right == required_right)
                || (query_left == required_right && query_right == required_left);
            same_operands && range_implies(*query_op, *required_op)
        }
        (
            Expr::Op {
                op: OpKind::Eq,
                left,
                right,
                ..
            },
            Expr::IsNull {
                expr,
                negated: true,
            },
        ) => left.as_ref() == expr.as_ref() || right.as_ref() == expr.as_ref(),
        (
            Expr::IsNull {
                expr: query_expr,
                negated: query_negated,
            },
            Expr::IsNull {
                expr: required_expr,
                negated: required_negated,
            },
        ) => query_expr == required_expr && (*query_negated || !*required_negated),
        (Expr::Const(query), Expr::Const(required)) => query == required,
        _ => false,
    }
}

fn range_implies(query: OpKind, required: OpKind) -> bool {
    query == required
        || matches!(
            (query, required),
            (OpKind::Gt, OpKind::GtEq) | (OpKind::Lt, OpKind::LtEq)
        )
}

/// An `IN (SELECT ...)` predicate converted into a semi/anti join.
struct SemiJoin {
    left: Expr,
    subquery: SelectQuery,
    negated: bool,
}

/// Splits `IN (SELECT ...)` conjuncts that can become semi/anti joins out of
/// the `WHERE` clause.
/// Finds uncorrelated `IN`/`ANY`/`ALL` subquery conjuncts that can be planned
/// as semi/anti joins. Only the matched subqueries are cloned.
fn find_semi_joins(where_clause: &Option<Expr>) -> Vec<SemiJoin> {
    let mut joins = Vec::new();
    let Some(where_clause) = where_clause else {
        return joins;
    };
    for_each_conjunct(where_clause, &mut |conjunct| {
        if let Some(semi_join) = semi_join_from_conjunct(conjunct) {
            joins.push(semi_join);
        }
    });
    joins
}

/// Rebuilds the `WHERE` clause without the conjuncts turned into semi joins.
/// Only called when at least one semi join was found.
fn strip_semi_joins(where_clause: &Option<Expr>) -> Option<Expr> {
    let where_clause = where_clause.as_ref()?;
    let mut kept = Vec::new();
    for_each_conjunct(where_clause, &mut |conjunct| {
        if semi_join_from_conjunct(conjunct).is_none() {
            kept.push(conjunct.clone());
        }
    });
    combine_conjuncts(kept)
}

/// Returns the semi/anti join described by one `WHERE` conjunct, if any.
fn semi_join_from_conjunct(conjunct: &Expr) -> Option<SemiJoin> {
    match conjunct {
        Expr::InSubquery {
            expr,
            subquery,
            negated,
        } if semi_joinable(subquery) && !subquery_correlation(subquery).0 => Some(SemiJoin {
            left: (**expr).clone(),
            subquery: (**subquery).clone(),
            negated: *negated,
        }),
        Expr::AnyAllSubquery {
            op: OpKind::Eq,
            quantifier: AnyAllQuantifier::Any,
            left,
            subquery,
        } if semi_joinable(subquery) && !subquery_correlation(subquery).0 => Some(SemiJoin {
            left: (**left).clone(),
            subquery: (**subquery).clone(),
            negated: false,
        }),
        Expr::AnyAllSubquery {
            op: OpKind::NotEq,
            quantifier: AnyAllQuantifier::All,
            left,
            subquery,
        } if semi_joinable(subquery) && !subquery_correlation(subquery).0 => Some(SemiJoin {
            left: (**left).clone(),
            subquery: (**subquery).clone(),
            negated: true,
        }),
        _ => None,
    }
}

/// Returns `true` when an `IN` subquery is a single-relation, single-column,
/// ungrouped, unlimited plain select.
fn semi_joinable(query: &SelectQuery) -> bool {
    query.set_op.is_none()
        && query.group_by.is_empty()
        && query.having.is_none()
        && !query.distinct
        && query.limit.is_none()
        && query.offset.is_none()
        && query.rtable.len() <= 1
        && (query.rtable.is_empty() || matches!(query.jointree, JoinTree::RangeTblRef(_)))
        && query.target_list.len() == 1
        && query
            .target_list
            .iter()
            .all(|entry| !entry.expr.contains_aggregate())
}

/// Returns whether a subquery references an enclosing query, and the
/// level-1 parameters it needs.
///
/// Only the subquery's own expressions are inspected; nested subqueries are
/// planned on their own and report their own parameters.
fn subquery_correlation(query: &SelectQuery) -> (bool, Vec<Var>) {
    let mut vars = Vec::new();
    for entry in &query.target_list {
        entry.expr.collect_vars(&mut vars);
    }
    if let Some(where_clause) = &query.where_clause {
        where_clause.collect_vars(&mut vars);
    }
    for expr in &query.group_by {
        expr.collect_vars(&mut vars);
    }
    if let Some(having) = &query.having {
        having.collect_vars(&mut vars);
    }
    for clause in &query.sort_clause {
        clause.expr.collect_vars(&mut vars);
    }
    for expr in &query.distinct_on {
        expr.collect_vars(&mut vars);
    }
    if let Some(rows) = &query.values {
        for row in rows {
            for expr in row {
                expr.collect_vars(&mut vars);
            }
        }
    }
    let correlated = vars.iter().any(|var| var.varlevelsup > 0);
    let mut params: Vec<Var> = vars
        .into_iter()
        .filter(|var| var.varlevelsup == 1)
        .collect();
    params.sort_by_key(|var| (var.varno, var.varattno));
    params.dedup_by_key(|var| (var.varno, var.varattno));
    (correlated, params)
}

/// Pushes simple predicates into a plain subquery, returning the rewritten
/// subquery plus the predicates that could not be pushed.
fn pushdown_into_subquery(
    rte_index: usize,
    subquery: &SelectQuery,
    filters: &[Expr],
) -> (SelectQuery, Vec<Expr>) {
    let mut subquery = subquery.clone();
    let simple = subquery.set_op.is_none()
        && subquery.values.is_none()
        && subquery.group_by.is_empty()
        && subquery.having.is_none()
        && !subquery.distinct
        && subquery.limit.is_none()
        && subquery.offset.is_none()
        && collect_window_functions(&subquery).is_empty()
        && subquery
            .target_list
            .iter()
            .all(|entry| !entry.expr.contains_aggregate());
    if !simple {
        return (subquery, filters.to_vec());
    }
    let mut remaining = Vec::new();
    for filter in filters {
        match pushdown_simple_filter(filter, rte_index, &subquery.target_list) {
            Some(pushed) => {
                subquery.where_clause = Some(match subquery.where_clause.take() {
                    Some(existing) => Expr::Bool {
                        op: crate::query::BoolOp::And,
                        args: vec![existing, pushed],
                    },
                    None => pushed,
                });
            }
            None => remaining.push(filter.clone()),
        }
    }
    (subquery, remaining)
}

/// Substitutes one output column of a subquery into a simple predicate.
fn pushdown_simple_filter(
    filter: &Expr,
    rte_index: usize,
    target_list: &[TargetEntry],
) -> Option<Expr> {
    match filter {
        Expr::Op {
            op,
            left,
            right,
            result_type,
        } => {
            if let Some(replacement) = var_replacement(left, rte_index, target_list) {
                return Some(Expr::Op {
                    op: *op,
                    left: Box::new(replacement),
                    right: right.clone(),
                    result_type: *result_type,
                });
            }
            if let Some(replacement) = var_replacement(right, rte_index, target_list) {
                return Some(Expr::Op {
                    op: *op,
                    left: left.clone(),
                    right: Box::new(replacement),
                    result_type: *result_type,
                });
            }
            None
        }
        Expr::IsNull { expr, negated } => {
            var_replacement(expr, rte_index, target_list).map(|replacement| Expr::IsNull {
                expr: Box::new(replacement),
                negated: *negated,
            })
        }
        _ => None,
    }
}

fn var_replacement(expr: &Expr, rte_index: usize, target_list: &[TargetEntry]) -> Option<Expr> {
    let Expr::Var(var) = expr else {
        return None;
    };
    if var.varno != rte_index || var.varlevelsup != 0 || var.varattno <= 0 {
        return None;
    }
    target_list
        .get((var.varattno as usize) - 1)
        .map(|entry| entry.expr.clone())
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

fn collect_inner_quals<'a>(tree: &'a JoinTree, f: &mut impl FnMut(&'a Expr)) {
    match tree {
        JoinTree::Empty | JoinTree::RangeTblRef(_) => {}
        JoinTree::Join(node) => {
            collect_inner_quals(&node.left, f);
            collect_inner_quals(&node.right, f);
            if !node.join_type.is_outer() {
                for qual in &node.quals {
                    f(qual);
                }
            }
        }
    }
}

/// Splits a conjunctive predicate into its leaf conjuncts by reference,
/// flattening nested `AND` nodes without cloning the expression tree.
fn for_each_conjunct<'a>(expr: &'a Expr, f: &mut impl FnMut(&'a Expr)) {
    if let Expr::Bool {
        op: crate::query::BoolOp::And,
        args,
    } = expr
    {
        for arg in args {
            for_each_conjunct(arg, f);
        }
    } else {
        f(expr);
    }
}

/// Fills `buffer` with the sorted, deduplicated level-0 RTE indexes
/// referenced by `expr`, reusing the caller's allocation.
fn conjunct_rte_refs(expr: &Expr, buffer: &mut Vec<usize>) {
    buffer.clear();
    expr.collect_rte_refs(buffer);
    buffer.sort_unstable();
    buffer.dedup();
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
        Expr::JsonFunction { kind, .. } => kind.sql_name().to_owned(),
        Expr::Aggregate(aggregate) => aggregate.name.clone(),
        Expr::Cast { expr, .. } => expr_label(expr),
        _ => "?column?".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{Planner, combine_conjuncts, for_each_conjunct};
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
        let clause = select.where_clause.unwrap();
        let mut conjuncts = Vec::new();
        for_each_conjunct(&clause, &mut |conjunct| conjuncts.push(conjunct.clone()));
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

    #[test]
    fn sort_key_not_in_target_list_sorts_before_project() {
        let catalog = catalog();
        let query = crate::analyze::analyze_statement(
            &catalog,
            "SELECT id FROM large ORDER BY payload",
        )
        .unwrap();
        let planner = Planner::new(&catalog);
        let plan = planner.plan(&query).unwrap();
        // Sort must not sit above a Project that dropped the sort key.
        match &plan {
            crate::plan::Plan::Project(project) => match project.input.as_ref() {
                crate::plan::Plan::Sort(sort) => {
                    assert!(matches!(sort.input.as_ref(), crate::plan::Plan::SeqScan(_)));
                }
                other => panic!("expected sort below project, got {}", other.node_name()),
            },
            other => panic!("expected project on top, got {}", other.node_name()),
        }
    }
}
