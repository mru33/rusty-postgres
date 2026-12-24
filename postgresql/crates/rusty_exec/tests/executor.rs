//! End-to-end executor tests: plan trees run through [`Executor`].

use rusty_catalog::Oid;
use rusty_exec::{Batch, ExecConfig, ExecError, Executor, InMemoryTable};
use rusty_funcs::FuncError;
use rusty_planner::cost::Cost;
use rusty_planner::plan::{
    DeletePlan, Filter, HashAggregate, HashJoin, InsertPlan, Limit, NestedLoopJoin, NodeStats,
    Plan, PlanColumn, Project, ResultPlan, SeqScan, Sort, UpdatePlan, ValuesPlan,
};
use rusty_planner::query::{
    AggregateExpr, Assignment, Const, ConstValue, Expr, JoinType, OpKind, ResolvedColumn,
    SortGroupClause, TargetEntry,
};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT4, OID_INT8, OID_NUMERIC, OID_TEXT};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn main_oid() -> Oid {
    Oid::new(16_384)
}

fn right_oid() -> Oid {
    Oid::new(16_385)
}

fn stats() -> NodeStats {
    NodeStats::new(Cost::new(0.0, 1.0), 1.0, 8)
}

fn column(name: &str, type_oid: u32) -> PlanColumn {
    PlanColumn::new(name, type_oid)
}

fn main_schema() -> Vec<PlanColumn> {
    vec![
        column("id", OID_INT4),
        column("grp", OID_TEXT),
        column("value", OID_INT4),
    ]
}

fn main_rows() -> Vec<Vec<Datum>> {
    vec![
        vec![Datum::Int4(1), Datum::Text("a".into()), Datum::Int4(10)],
        vec![Datum::Int4(2), Datum::Text("b".into()), Datum::Int4(20)],
        vec![Datum::Int4(3), Datum::Text("a".into()), Datum::Int4(30)],
        vec![Datum::Int4(4), Datum::Null, Datum::Null],
        vec![Datum::Int4(5), Datum::Text("b".into()), Datum::Int4(50)],
    ]
}

fn main_table() -> InMemoryTable {
    InMemoryTable::from_rows(main_schema(), main_rows()).unwrap()
}

fn right_schema() -> Vec<PlanColumn> {
    vec![column("fk", OID_INT4), column("label", OID_TEXT)]
}

fn right_table() -> InMemoryTable {
    InMemoryTable::from_rows(
        right_schema(),
        vec![
            vec![Datum::Int4(1), Datum::Text("one".into())],
            vec![Datum::Int4(1), Datum::Text("uno".into())],
            vec![Datum::Int4(3), Datum::Text("three".into())],
            vec![Datum::Null, Datum::Text("nil".into())],
            vec![Datum::Int4(5), Datum::Text("five".into())],
        ],
    )
    .unwrap()
}

fn executor() -> Executor {
    let mut executor = Executor::new();
    executor.add_in_memory_table(main_oid(), main_table());
    executor.add_in_memory_table(right_oid(), right_table());
    executor
}

fn int4_const(value: i32) -> Expr {
    Expr::Const(Const {
        value: ConstValue::Number(value.to_string()),
        const_type: OID_INT4,
    })
}

fn text_const(value: &str) -> Expr {
    Expr::Const(Const {
        value: ConstValue::String(value.to_owned()),
        const_type: OID_TEXT,
    })
}

fn numeric_const(value: &str) -> Expr {
    Expr::Const(Const {
        value: ConstValue::Number(value.to_owned()),
        const_type: OID_NUMERIC,
    })
}

fn var(varno: usize, attno: i16, name: &str, type_oid: u32) -> Expr {
    Expr::Var(rusty_planner::query::Var {
        varno,
        varattno: attno,
        relation: format!("r{varno}"),
        name: name.to_owned(),
        var_type: type_oid,
        varlevelsup: 0,
    })
}

fn op(kind: OpKind, left: Expr, right: Expr, result_type: u32) -> Expr {
    Expr::Op {
        op: kind,
        left: Box::new(left),
        right: Box::new(right),
        result_type,
    }
}

fn compare(kind: OpKind, left: Expr, right: Expr) -> Expr {
    op(kind, left, right, OID_BOOL)
}

fn scan(relation_oid: Oid, rte_index: usize, schema: &[PlanColumn]) -> Plan {
    Plan::SeqScan(SeqScan {
        rte_index,
        alias: "t".into(),
        relation_name: "t".into(),
        relation_oid,
        filter: None,
        parallel_aware: false,
        schema: schema.to_vec(),
        stats: stats(),
    })
}

fn scan_filtered(relation_oid: Oid, rte_index: usize, schema: &[PlanColumn], filter: Expr) -> Plan {
    Plan::SeqScan(SeqScan {
        rte_index,
        alias: "t".into(),
        relation_name: "t".into(),
        relation_oid,
        filter: Some(filter),
        parallel_aware: false,
        schema: schema.to_vec(),
        stats: stats(),
    })
}

fn filter(input: Plan, predicate: Expr, schema: &[PlanColumn]) -> Plan {
    Plan::Filter(Filter {
        input: Box::new(input),
        predicate,
        schema: schema.to_vec(),
        stats: stats(),
    })
}

fn project(input: Plan, targets: Vec<TargetEntry>, schema: Vec<PlanColumn>) -> Plan {
    Plan::Project(Project {
        input: Box::new(input),
        target_list: targets,
        schema,
        stats: stats(),
    })
}

fn target(resno: usize, name: &str, expr: Expr) -> TargetEntry {
    TargetEntry {
        resno,
        name: name.to_owned(),
        expr,
    }
}

fn sort(input: Plan, keys: Vec<SortGroupClause>, schema: &[PlanColumn]) -> Plan {
    Plan::Sort(Sort {
        input: Box::new(input),
        sort_keys: keys,
        schema: schema.to_vec(),
        stats: stats(),
    })
}

fn sort_key(expr: Expr, ascending: bool, nulls_first: bool) -> SortGroupClause {
    SortGroupClause {
        expr,
        ascending,
        nulls_first,
    }
}

fn limit(input: Plan, limit: Option<i64>, offset: i64, schema: &[PlanColumn]) -> Plan {
    Plan::Limit(Limit {
        input: Box::new(input),
        limit,
        offset,
        schema: schema.to_vec(),
        stats: stats(),
    })
}

fn values(rows: Vec<Vec<Expr>>, schema: Vec<PlanColumn>) -> Plan {
    Plan::Values(ValuesPlan {
        rows,
        schema,
        stats: stats(),
    })
}

fn aggregate(
    input: Plan,
    group_by: Vec<Expr>,
    aggregates: Vec<Expr>,
    schema: Vec<PlanColumn>,
) -> Plan {
    Plan::HashAggregate(HashAggregate {
        input: Box::new(input),
        group_by,
        aggregates,
        schema,
        stats: stats(),
    })
}

fn agg(
    name: &str,
    args: Vec<Expr>,
    distinct: bool,
    filter: Option<Expr>,
    star: bool,
    result_type: u32,
) -> Expr {
    Expr::Aggregate(AggregateExpr {
        name: name.to_owned(),
        args,
        distinct,
        filter: filter.map(Box::new),
        order_by: Vec::new(),
        star,
        within_group: Vec::new(),
        result_type,
    })
}

fn hash_join(
    build: Plan,
    probe: Plan,
    schema: Vec<PlanColumn>,
    join_type: JoinType,
    pairs: Vec<(Expr, Expr)>,
    join_filter: Option<Expr>,
) -> Plan {
    Plan::HashJoin(HashJoin {
        build: Box::new(build),
        probe: Box::new(probe),
        join_type,
        hash_condition: pairs,
        join_filter,
        null_aware: false,
        parallel_aware: false,
        schema,
        stats: stats(),
    })
}

fn nested_loop(
    left: Plan,
    right: Plan,
    schema: Vec<PlanColumn>,
    join_type: JoinType,
    condition: Option<Expr>,
) -> Plan {
    Plan::NestedLoopJoin(NestedLoopJoin {
        left: Box::new(left),
        right: Box::new(right),
        join_type,
        condition,
        schema,
        stats: stats(),
    })
}

fn run(executor: &Executor, plan: &Plan) -> Vec<Vec<Datum>> {
    let batches = executor.execute(plan).unwrap();
    batches.iter().flat_map(Batch::rows).collect::<Vec<_>>()
}

fn run_one_column(executor: &Executor, plan: &Plan) -> Vec<Datum> {
    run(executor, plan)
        .into_iter()
        .map(|row| row[0].clone())
        .collect()
}

fn plan_error(executor: &Executor, plan: &Plan) -> ExecError {
    executor.execute(plan).unwrap_err()
}

// ---------------------------------------------------------------------------
// Scan / filter / project
// ---------------------------------------------------------------------------

#[test]
fn scan_returns_every_row() {
    let executor = executor();
    let plan = scan(main_oid(), 1, &main_schema());
    assert_eq!(run(&executor, &plan).len(), 5);
}

#[test]
fn scan_applies_a_pushed_down_filter() {
    let executor = executor();
    let plan = scan_filtered(
        main_oid(),
        1,
        &main_schema(),
        compare(OpKind::Gt, var(1, 1, "id", OID_INT4), int4_const(3)),
    );
    assert_eq!(
        run_one_column(&executor, &plan),
        vec![Datum::Int4(4), Datum::Int4(5)]
    );
}

#[test]
fn filter_drops_false_and_null_predicates() {
    let executor = executor();
    let plan = filter(
        scan(main_oid(), 1, &main_schema()),
        compare(OpKind::Eq, var(1, 2, "grp", OID_TEXT), text_const("a")),
        &main_schema(),
    );
    assert_eq!(
        run_one_column(&executor, &plan),
        vec![Datum::Int4(1), Datum::Int4(3)]
    );
}

#[test]
fn project_computes_expressions() {
    let executor = executor();
    let plan = project(
        scan(main_oid(), 1, &main_schema()),
        vec![
            target(1, "id", var(1, 1, "id", OID_INT4)),
            target(
                2,
                "plus",
                op(
                    OpKind::Add,
                    var(1, 1, "id", OID_INT4),
                    int4_const(100),
                    OID_INT4,
                ),
            ),
        ],
        vec![column("id", OID_INT4), column("plus", OID_INT4)],
    );
    let rows = run(&executor, &plan);
    assert_eq!(rows[0], vec![Datum::Int4(1), Datum::Int4(101)]);
    assert_eq!(rows[4], vec![Datum::Int4(5), Datum::Int4(105)]);
}

#[test]
fn project_keeps_nulls() {
    let executor = executor();
    let plan = project(
        scan(main_oid(), 1, &main_schema()),
        vec![target(
            1,
            "value",
            op(
                OpKind::Add,
                var(1, 3, "value", OID_INT4),
                int4_const(1),
                OID_INT4,
            ),
        )],
        vec![column("value", OID_INT4)],
    );
    let values = run_one_column(&executor, &plan);
    assert_eq!(values[3], Datum::Null);
    assert_eq!(values[0], Datum::Int4(11));
}

// ---------------------------------------------------------------------------
// Limit / offset
// ---------------------------------------------------------------------------

#[test]
fn limit_and_offset_slice_the_stream() {
    let executor = executor();
    let plan = limit(
        scan(main_oid(), 1, &main_schema()),
        Some(2),
        1,
        &main_schema(),
    );
    assert_eq!(
        run_one_column(&executor, &plan),
        vec![Datum::Int4(2), Datum::Int4(3)]
    );
}

#[test]
fn limit_zero_returns_nothing() {
    let executor = executor();
    let plan = limit(
        scan(main_oid(), 1, &main_schema()),
        Some(0),
        0,
        &main_schema(),
    );
    assert!(run(&executor, &plan).is_empty());
}

#[test]
fn offset_past_the_end_returns_nothing() {
    let executor = executor();
    let plan = limit(
        scan(main_oid(), 1, &main_schema()),
        None,
        100,
        &main_schema(),
    );
    assert!(run(&executor, &plan).is_empty());
}

#[test]
fn limit_larger_than_input_returns_everything() {
    let executor = executor();
    let plan = limit(
        scan(main_oid(), 1, &main_schema()),
        Some(100),
        0,
        &main_schema(),
    );
    assert_eq!(run(&executor, &plan).len(), 5);
}

// ---------------------------------------------------------------------------
// Sort
// ---------------------------------------------------------------------------

#[test]
fn sort_ascending_places_nulls_last() {
    let executor = executor();
    let plan = sort(
        scan(main_oid(), 1, &main_schema()),
        vec![sort_key(var(1, 2, "grp", OID_TEXT), true, false)],
        &main_schema(),
    );
    let groups = run(&executor, &plan)
        .into_iter()
        .map(|row| row[1].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        groups,
        vec![
            Datum::Text("a".into()),
            Datum::Text("a".into()),
            Datum::Text("b".into()),
            Datum::Text("b".into()),
            Datum::Null,
        ]
    );
}

#[test]
fn sort_descending_places_nulls_first() {
    let executor = executor();
    let plan = sort(
        scan(main_oid(), 1, &main_schema()),
        vec![sort_key(var(1, 2, "grp", OID_TEXT), false, true)],
        &main_schema(),
    );
    let groups = run(&executor, &plan)
        .into_iter()
        .map(|row| row[1].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        groups,
        vec![
            Datum::Null,
            Datum::Text("b".into()),
            Datum::Text("b".into()),
            Datum::Text("a".into()),
            Datum::Text("a".into()),
        ]
    );
}

#[test]
fn sort_is_stable_for_equal_keys() {
    let executor = executor();
    let plan = sort(
        scan(main_oid(), 1, &main_schema()),
        vec![sort_key(var(1, 2, "grp", OID_TEXT), true, false)],
        &main_schema(),
    );
    let ids = run(&executor, &plan)
        .into_iter()
        .map(|row| row[0].clone())
        .collect::<Vec<_>>();
    // "a" rows were id 1 then 3, "b" rows 2 then 5, NULL last (id 4).
    assert_eq!(
        ids,
        vec![
            Datum::Int4(1),
            Datum::Int4(3),
            Datum::Int4(2),
            Datum::Int4(5),
            Datum::Int4(4),
        ]
    );
}

#[test]
fn sort_supports_multiple_keys() {
    let executor = executor();
    let plan = sort(
        scan(main_oid(), 1, &main_schema()),
        vec![
            sort_key(var(1, 2, "grp", OID_TEXT), true, false),
            sort_key(var(1, 1, "id", OID_INT4), false, true),
        ],
        &main_schema(),
    );
    let ids = run(&executor, &plan)
        .into_iter()
        .map(|row| row[0].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec![
            Datum::Int4(3),
            Datum::Int4(1),
            Datum::Int4(5),
            Datum::Int4(2),
            Datum::Int4(4),
        ]
    );
}

#[test]
fn sort_over_a_projection_resolves_output_columns() {
    let executor = executor();
    let projected = project(
        scan(main_oid(), 1, &main_schema()),
        vec![
            target(1, "id", var(1, 1, "id", OID_INT4)),
            target(2, "grp", var(1, 2, "grp", OID_TEXT)),
        ],
        vec![column("id", OID_INT4), column("grp", OID_TEXT)],
    );
    let plan = sort(
        projected,
        vec![sort_key(var(1, 1, "id", OID_INT4), false, true)],
        &[column("id", OID_INT4), column("grp", OID_TEXT)],
    );
    assert_eq!(
        run_one_column(&executor, &plan),
        vec![
            Datum::Int4(5),
            Datum::Int4(4),
            Datum::Int4(3),
            Datum::Int4(2),
            Datum::Int4(1),
        ]
    );
}

// ---------------------------------------------------------------------------
// Hash join
// ---------------------------------------------------------------------------

fn join_pairs() -> Vec<(Expr, Expr)> {
    vec![(var(1, 1, "id", OID_INT4), var(2, 1, "fk", OID_INT4))]
}

fn join_schema() -> Vec<PlanColumn> {
    let mut schema = main_schema();
    schema.extend(right_schema());
    schema
}

#[test]
fn hash_join_inner_with_duplicates() {
    let executor = executor();
    let plan = hash_join(
        scan(right_oid(), 2, &right_schema()),
        scan(main_oid(), 1, &main_schema()),
        join_schema(),
        JoinType::Inner,
        join_pairs(),
        None,
    );
    let rows = run(&executor, &plan);
    // id 1 matches twice, id 3 and id 5 once each.
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows.iter().map(|row| row[0].clone()).collect::<Vec<_>>(),
        vec![
            Datum::Int4(1),
            Datum::Int4(1),
            Datum::Int4(3),
            Datum::Int4(5)
        ]
    );
}

#[test]
fn hash_join_left_outer_preserves_probe_rows() {
    let executor = executor();
    let plan = hash_join(
        scan(right_oid(), 2, &right_schema()),
        scan(main_oid(), 1, &main_schema()),
        join_schema(),
        JoinType::Left,
        join_pairs(),
        None,
    );
    let rows = run(&executor, &plan);
    assert_eq!(rows.len(), 6);
    let unmatched: Vec<&Vec<Datum>> = rows
        .iter()
        .filter(|row| row[1] == Datum::Text("b".into()) && row[3].is_null())
        .collect();
    assert_eq!(unmatched.len(), 1);
    assert_eq!(unmatched[0][0], Datum::Int4(2));
}

#[test]
fn hash_join_never_matches_null_keys() {
    let executor = executor();
    let plan = hash_join(
        scan(right_oid(), 2, &right_schema()),
        scan(main_oid(), 1, &main_schema()),
        join_schema(),
        JoinType::Inner,
        join_pairs(),
        None,
    );
    let rows = run(&executor, &plan);
    assert!(rows.iter().all(|row| !row[0].is_null()));
    assert!(rows.iter().all(|row| !row[3].is_null()));
}

#[test]
fn hash_join_applies_the_join_filter() {
    let executor = executor();
    let plan = hash_join(
        scan(right_oid(), 2, &right_schema()),
        scan(main_oid(), 1, &main_schema()),
        join_schema(),
        JoinType::Inner,
        join_pairs(),
        Some(compare(
            OpKind::Eq,
            var(2, 2, "label", OID_TEXT),
            text_const("uno"),
        )),
    );
    let rows = run(&executor, &plan);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][4], Datum::Text("uno".into()));
}

// ---------------------------------------------------------------------------
// Nested loop join
// ---------------------------------------------------------------------------

#[test]
fn nested_loop_inner_join() {
    let executor = executor();
    let left = scan(main_oid(), 1, &main_schema());
    let right = scan(right_oid(), 2, &right_schema());
    let plan = nested_loop(
        left,
        right,
        join_schema(),
        JoinType::Inner,
        Some(compare(
            OpKind::Eq,
            var(1, 1, "id", OID_INT4),
            var(2, 1, "fk", OID_INT4),
        )),
    );
    assert_eq!(run(&executor, &plan).len(), 4);
}

#[test]
fn nested_loop_left_join_preserves_left_rows() {
    let executor = executor();
    let left = scan(main_oid(), 1, &main_schema());
    let right = scan(right_oid(), 2, &right_schema());
    let plan = nested_loop(
        left,
        right,
        join_schema(),
        JoinType::Left,
        Some(compare(
            OpKind::Eq,
            var(1, 1, "id", OID_INT4),
            var(2, 1, "fk", OID_INT4),
        )),
    );
    let rows = run(&executor, &plan);
    // 4 matches plus one null-extended row for each of id 2 and id 4.
    assert_eq!(rows.len(), 6);
    assert_eq!(rows.iter().filter(|row| row[3].is_null()).count(), 2);
}

#[test]
fn nested_loop_cross_join_without_condition() {
    let executor = executor();
    let left = limit(
        scan(main_oid(), 1, &main_schema()),
        Some(2),
        0,
        &main_schema(),
    );
    let right = limit(
        scan(right_oid(), 2, &right_schema()),
        Some(3),
        0,
        &right_schema(),
    );
    let plan = nested_loop(left, right, join_schema(), JoinType::Cross, None);
    assert_eq!(run(&executor, &plan).len(), 6);
}

// ---------------------------------------------------------------------------
// Aggregation and distinct
// ---------------------------------------------------------------------------

#[test]
fn hash_aggregate_groups_and_counts() {
    let executor = executor();
    let plan = aggregate(
        scan(main_oid(), 1, &main_schema()),
        vec![var(1, 2, "grp", OID_TEXT)],
        vec![
            agg("count", Vec::new(), false, None, true, OID_INT8),
            agg(
                "sum",
                vec![var(1, 3, "value", OID_INT4)],
                false,
                None,
                false,
                OID_INT8,
            ),
        ],
        vec![
            column("grp", OID_TEXT),
            column("count", OID_INT8),
            column("sum", OID_INT8),
        ],
    );
    let rows = run(&executor, &plan);
    assert_eq!(rows.len(), 3);
    // First-seen order: a, b, NULL.
    assert_eq!(rows[0][0], Datum::Text("a".into()));
    assert_eq!(rows[0][1], Datum::Int8(2));
    assert_eq!(rows[0][2], Datum::Int8(40));
    assert_eq!(rows[1][2], Datum::Int8(70));
    assert_eq!(rows[2][1], Datum::Int8(1));
    assert_eq!(rows[2][2], Datum::Null);
}

#[test]
fn hash_aggregate_scalar_over_empty_input() {
    let executor = executor();
    let empty = filter(
        scan(main_oid(), 1, &main_schema()),
        compare(OpKind::Eq, int4_const(1), int4_const(2)),
        &main_schema(),
    );
    let plan = aggregate(
        empty,
        Vec::new(),
        vec![
            agg("count", Vec::new(), false, None, true, OID_INT8),
            agg(
                "sum",
                vec![var(1, 3, "value", OID_INT4)],
                false,
                None,
                false,
                OID_INT8,
            ),
        ],
        vec![column("count", OID_INT8), column("sum", OID_INT8)],
    );
    let rows = run(&executor, &plan);
    assert_eq!(rows, vec![vec![Datum::Int8(0), Datum::Null]]);
}

#[test]
fn hash_aggregate_grouped_over_empty_input_is_empty() {
    let executor = executor();
    let empty = limit(
        scan(main_oid(), 1, &main_schema()),
        Some(0),
        0,
        &main_schema(),
    );
    let plan = aggregate(
        empty,
        vec![var(1, 2, "grp", OID_TEXT)],
        vec![agg("count", Vec::new(), false, None, true, OID_INT8)],
        vec![column("grp", OID_TEXT), column("count", OID_INT8)],
    );
    assert!(run(&executor, &plan).is_empty());
}

#[test]
fn hash_aggregate_min_max_avg() {
    let executor = executor();
    let plan = aggregate(
        scan(main_oid(), 1, &main_schema()),
        Vec::new(),
        vec![
            agg(
                "min",
                vec![var(1, 3, "value", OID_INT4)],
                false,
                None,
                false,
                OID_INT4,
            ),
            agg(
                "max",
                vec![var(1, 3, "value", OID_INT4)],
                false,
                None,
                false,
                OID_INT4,
            ),
            agg(
                "avg",
                vec![var(1, 3, "value", OID_INT4)],
                false,
                None,
                false,
                OID_NUMERIC,
            ),
        ],
        vec![
            column("min", OID_INT4),
            column("max", OID_INT4),
            column("avg", OID_NUMERIC),
        ],
    );
    let rows = run(&executor, &plan);
    assert_eq!(rows[0][0], Datum::Int4(10));
    assert_eq!(rows[0][1], Datum::Int4(50));
    assert!(rows[0][2].to_string().starts_with("27.5"));
}

#[test]
fn hash_aggregate_honors_filter() {
    let executor = executor();
    let plan = aggregate(
        scan(main_oid(), 1, &main_schema()),
        Vec::new(),
        vec![agg(
            "sum",
            vec![var(1, 3, "value", OID_INT4)],
            false,
            Some(compare(
                OpKind::Eq,
                var(1, 2, "grp", OID_TEXT),
                text_const("a"),
            )),
            false,
            OID_INT8,
        )],
        vec![column("sum", OID_INT8)],
    );
    assert_eq!(run(&executor, &plan), vec![vec![Datum::Int8(40)]]);
}

#[test]
fn hash_aggregate_count_distinct() {
    let executor = executor();
    let plan = aggregate(
        scan(main_oid(), 1, &main_schema()),
        Vec::new(),
        vec![agg(
            "count",
            vec![var(1, 3, "value", OID_INT4)],
            true,
            None,
            false,
            OID_INT8,
        )],
        vec![column("count", OID_INT8)],
    );
    assert_eq!(run(&executor, &plan), vec![vec![Datum::Int8(4)]]);
}

#[test]
fn hash_aggregate_treats_equal_numerics_as_one_group() {
    let executor = Executor::new();
    let schema = vec![column("n", OID_NUMERIC)];
    let input = values(
        vec![
            vec![numeric_const("1.0")],
            vec![numeric_const("1.00")],
            vec![numeric_const("2")],
        ],
        schema,
    );
    let grouped = aggregate(
        input.clone(),
        vec![var(1, 1, "n", OID_NUMERIC)],
        vec![agg("count", Vec::new(), false, None, true, OID_INT8)],
        vec![column("n", OID_NUMERIC), column("count", OID_INT8)],
    );
    let rows = run(&executor, &grouped);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][1], Datum::Int8(2));
    assert_eq!(rows[1][1], Datum::Int8(1));

    let distinct = aggregate(
        input,
        Vec::new(),
        vec![
            agg(
                "count",
                vec![var(1, 1, "n", OID_NUMERIC)],
                true,
                None,
                false,
                OID_INT8,
            ),
            agg(
                "sum",
                vec![var(1, 1, "n", OID_NUMERIC)],
                true,
                None,
                false,
                OID_NUMERIC,
            ),
        ],
        vec![column("count", OID_INT8), column("sum", OID_NUMERIC)],
    );
    let rows = run(&executor, &distinct);
    assert_eq!(rows[0][0], Datum::Int8(2));
    match &rows[0][1] {
        Datum::Numeric(value) => {
            assert_eq!(value, &rusty_types::numeric::Numeric::parse("3").unwrap())
        }
        other => panic!("expected numeric sum, got {other:?}"),
    }
}

#[test]
fn distinct_is_a_grouping_aggregate() {
    let executor = executor();
    let plan = aggregate(
        scan(main_oid(), 1, &main_schema()),
        vec![var(1, 2, "grp", OID_TEXT)],
        Vec::new(),
        vec![column("grp", OID_TEXT)],
    );
    let groups = run_one_column(&executor, &plan);
    assert_eq!(
        groups,
        vec![
            Datum::Text("a".into()),
            Datum::Text("b".into()),
            Datum::Null
        ]
    );
}

// ---------------------------------------------------------------------------
// Values and Result
// ---------------------------------------------------------------------------

#[test]
fn values_scan_evaluates_rows() {
    let executor = executor();
    let plan = values(
        vec![
            vec![int4_const(1), text_const("a")],
            vec![int4_const(2), text_const("b")],
        ],
        vec![column("id", OID_INT4), column("grp", OID_TEXT)],
    );
    assert_eq!(
        run(&executor, &plan),
        vec![
            vec![Datum::Int4(1), Datum::Text("a".into())],
            vec![Datum::Int4(2), Datum::Text("b".into())],
        ]
    );
}

#[test]
fn result_produces_one_row() {
    let executor = executor();
    let plan = Plan::Result(ResultPlan {
        one_row: true,
        filter: None,
        target_list: vec![target(
            1,
            "answer",
            op(OpKind::Add, int4_const(40), int4_const(2), OID_INT4),
        )],
        schema: vec![column("answer", OID_INT4)],
        stats: stats(),
    });
    assert_eq!(run(&executor, &plan), vec![vec![Datum::Int4(42)]]);
}

#[test]
fn result_filter_can_remove_the_row() {
    let executor = executor();
    let plan = Plan::Result(ResultPlan {
        one_row: true,
        filter: Some(compare(OpKind::Eq, int4_const(1), int4_const(2))),
        target_list: vec![target(1, "one", int4_const(1))],
        schema: vec![column("one", OID_INT4)],
        stats: stats(),
    });
    assert!(run(&executor, &plan).is_empty());
}

// ---------------------------------------------------------------------------
// DML
// ---------------------------------------------------------------------------

#[test]
fn insert_with_returning() {
    let executor = executor();
    let plan = Plan::Insert(InsertPlan {
        relation_name: "t".into(),
        relation_oid: main_oid(),
        columns: main_schema(),
        source: Box::new(values(
            vec![vec![int4_const(6), text_const("c"), int4_const(60)]],
            main_schema(),
        )),
        on_conflict: None,
        returning: vec![
            target(1, "id", var(1, 1, "id", OID_INT4)),
            target(2, "grp", var(1, 2, "grp", OID_TEXT)),
        ],
        stats: stats(),
    });
    let rows = run(&executor, &plan);
    assert_eq!(rows, vec![vec![Datum::Int4(6), Datum::Text("c".into())]]);
    let stored = executor
        .execute(&scan(main_oid(), 1, &main_schema()))
        .unwrap();
    let stored: Vec<_> = stored.iter().flat_map(Batch::rows).collect();
    assert_eq!(stored.len(), 6);
    assert_eq!(stored[5][2], Datum::Int4(60));
}

#[test]
fn update_with_returning() {
    let mut executor = Executor::new();
    executor.add_in_memory_table(main_oid(), main_table());
    let input = scan_filtered(
        main_oid(),
        1,
        &main_schema(),
        compare(OpKind::Eq, var(1, 2, "grp", OID_TEXT), text_const("a")),
    );
    let plan = Plan::Update(UpdatePlan {
        relation_name: "t".into(),
        relation_oid: main_oid(),
        assignments: vec![Assignment {
            column: ResolvedColumn {
                name: "value".into(),
                attnum: 3,
                type_oid: OID_INT4,
                not_null: false,
                hidden_from_star: false,
            },
            value: op(
                OpKind::Add,
                var(1, 3, "value", OID_INT4),
                int4_const(100),
                OID_INT4,
            ),
        }],
        input: Box::new(input),
        returning: vec![
            target(1, "id", var(1, 1, "id", OID_INT4)),
            target(2, "value", var(1, 3, "value", OID_INT4)),
        ],
        stats: stats(),
    });
    let rows = run(&executor, &plan);
    assert_eq!(
        rows,
        vec![
            vec![Datum::Int4(1), Datum::Int4(110)],
            vec![Datum::Int4(3), Datum::Int4(130)],
        ]
    );
    let stored: Vec<_> = executor
        .execute(&scan(main_oid(), 1, &main_schema()))
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect();
    assert_eq!(stored[0][2], Datum::Int4(110));
    assert_eq!(stored[2][2], Datum::Int4(130));
}

#[test]
fn delete_with_returning() {
    let mut executor = Executor::new();
    let table = main_table();
    executor.add_in_memory_table(main_oid(), table.clone());
    let input = scan_filtered(
        main_oid(),
        1,
        &main_schema(),
        compare(OpKind::Eq, var(1, 1, "id", OID_INT4), int4_const(2)),
    );
    let plan = Plan::Delete(DeletePlan {
        relation_name: "t".into(),
        relation_oid: main_oid(),
        input: Box::new(input),
        returning: vec![
            target(1, "id", var(1, 1, "id", OID_INT4)),
            target(2, "grp", var(1, 2, "grp", OID_TEXT)),
        ],
        stats: stats(),
    });
    let rows = run(&executor, &plan);
    assert_eq!(rows, vec![vec![Datum::Int4(2), Datum::Text("b".into())]]);
    assert_eq!(table.rows().len(), 4);
}

// ---------------------------------------------------------------------------
// Batch-size invariance, overflow, memory
// ---------------------------------------------------------------------------

fn mixed_plan() -> Plan {
    let projected = project(
        filter(
            scan(main_oid(), 1, &main_schema()),
            Expr::IsNull {
                expr: Box::new(var(1, 3, "value", OID_INT4)),
                negated: true,
            },
            &main_schema(),
        ),
        vec![
            target(1, "id", var(1, 1, "id", OID_INT4)),
            target(
                2,
                "double",
                op(
                    OpKind::Mul,
                    var(1, 3, "value", OID_INT4),
                    int4_const(2),
                    OID_INT4,
                ),
            ),
            target(3, "grp", var(1, 2, "grp", OID_TEXT)),
        ],
        vec![
            column("id", OID_INT4),
            column("double", OID_INT4),
            column("grp", OID_TEXT),
        ],
    );
    sort(
        limit(
            projected,
            Some(4),
            0,
            &[
                column("id", OID_INT4),
                column("double", OID_INT4),
                column("grp", OID_TEXT),
            ],
        ),
        vec![sort_key(var(1, 3, "grp", OID_TEXT), true, false)],
        &[
            column("id", OID_INT4),
            column("double", OID_INT4),
            column("grp", OID_TEXT),
        ],
    )
}

#[test]
fn batch_size_one_matches_large_batches() {
    let plan = mixed_plan();
    let mut row_mode = Executor::with_config(ExecConfig::row_mode());
    row_mode.add_in_memory_table(main_oid(), main_table());
    let mut vector_mode = Executor::with_config(ExecConfig::with_batch_size(1024));
    vector_mode.add_in_memory_table(main_oid(), main_table());
    let rows = run(&row_mode, &plan);
    let vector_rows = run(&vector_mode, &plan);
    assert_eq!(rows, vector_rows);
    assert_eq!(rows.len(), 4);
}

#[test]
fn aggregate_is_batch_size_invariant() {
    let plan = aggregate(
        scan(main_oid(), 1, &main_schema()),
        vec![var(1, 2, "grp", OID_TEXT)],
        vec![agg(
            "sum",
            vec![var(1, 3, "value", OID_INT4)],
            false,
            None,
            false,
            OID_INT8,
        )],
        vec![column("grp", OID_TEXT), column("sum", OID_INT8)],
    );
    let mut row_mode = Executor::with_config(ExecConfig::row_mode());
    row_mode.add_in_memory_table(main_oid(), main_table());
    let mut vector_mode = Executor::with_config(ExecConfig::with_batch_size(1024));
    vector_mode.add_in_memory_table(main_oid(), main_table());
    assert_eq!(run(&row_mode, &plan), run(&vector_mode, &plan));
}

#[test]
fn integer_overflow_is_reported() {
    let executor = executor();
    let plan = project(
        scan(main_oid(), 1, &main_schema()),
        vec![target(
            1,
            "overflow",
            op(
                OpKind::Add,
                var(1, 1, "id", OID_INT4),
                int4_const(i32::MAX),
                OID_INT4,
            ),
        )],
        vec![column("overflow", OID_INT4)],
    );
    match plan_error(&executor, &plan) {
        ExecError::Function(FuncError::Overflow) => {}
        other => panic!("expected overflow, got {other:?}"),
    }
}

#[test]
fn division_by_zero_is_reported() {
    let executor = executor();
    let plan = project(
        scan(main_oid(), 1, &main_schema()),
        vec![target(
            1,
            "bad",
            op(
                OpKind::Div,
                var(1, 1, "id", OID_INT4),
                int4_const(0),
                OID_INT4,
            ),
        )],
        vec![column("bad", OID_INT4)],
    );
    match plan_error(&executor, &plan) {
        ExecError::Function(FuncError::DivisionByZero) => {}
        other => panic!("expected division by zero, got {other:?}"),
    }
}

#[test]
fn work_mem_exhaustion_is_a_clean_error() {
    let mut executor = Executor::with_config(ExecConfig::default().with_work_mem(1));
    executor.add_in_memory_table(main_oid(), main_table());
    let plan = sort(
        scan(main_oid(), 1, &main_schema()),
        vec![sort_key(var(1, 1, "id", OID_INT4), true, false)],
        &main_schema(),
    );
    match plan_error(&executor, &plan) {
        ExecError::OutOfMemory { limit, .. } => assert_eq!(limit, Some(1)),
        other => panic!("expected OutOfMemory, got {other:?}"),
    }
}

#[test]
fn missing_provider_is_a_plan_error() {
    let executor = Executor::new();
    let plan = scan(main_oid(), 1, &main_schema());
    assert!(matches!(plan_error(&executor, &plan), ExecError::Plan(_)));
}

mod extra;
