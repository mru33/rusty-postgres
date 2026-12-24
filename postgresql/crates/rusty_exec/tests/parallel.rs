//! Parallel join/aggregate, `LIMIT ... WITH TIES` and EXPLAIN ANALYZE tests.

use rusty_catalog::Oid;
use rusty_exec::{Batch, ExecConfig, Executor, InMemoryTable};
use rusty_planner::cost::Cost;
use rusty_planner::plan::{
    Filter, HashAggregate, HashJoin, NodeStats, Plan, PlanColumn, SeqScan, Sort,
};
use rusty_planner::query::{
    AggregateExpr, Const, ConstValue, Expr, JoinType, OpKind, SortGroupClause, Var,
};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT4, OID_INT8, OID_TEXT};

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

fn right_schema() -> Vec<PlanColumn> {
    vec![column("fk", OID_INT4), column("label", OID_TEXT)]
}

fn main_rows() -> Vec<Vec<Datum>> {
    (0..100)
        .map(|index| {
            let group = if index % 10 == 0 {
                Datum::Null
            } else {
                Datum::Text(format!("g{}", index % 5))
            };
            vec![Datum::Int4(index), group, Datum::Int4(index % 7)]
        })
        .collect()
}

fn right_rows() -> Vec<Vec<Datum>> {
    (0..30)
        .map(|index| vec![Datum::Int4(index % 50), Datum::Text(format!("l{index}"))])
        .collect()
}

fn executor_with(workers: usize, work_mem: Option<usize>, batch_size: usize) -> Executor {
    let config = ExecConfig {
        batch_size,
        work_mem,
        ..ExecConfig::default()
    }
    .with_parallel_workers(workers);
    let mut executor = Executor::with_config(config);
    executor.add_in_memory_table(
        main_oid(),
        InMemoryTable::from_rows(main_schema(), main_rows()).unwrap(),
    );
    executor.add_in_memory_table(
        right_oid(),
        InMemoryTable::from_rows(right_schema(), right_rows()).unwrap(),
    );
    executor
}

fn executor() -> Executor {
    executor_with(0, None, 1024)
}

fn var(varno: usize, attno: i16, name: &str, type_oid: u32) -> Expr {
    Expr::Var(Var {
        varno,
        varattno: attno,
        relation: format!("r{varno}"),
        name: name.into(),
        var_type: type_oid,
        varlevelsup: 0,
    })
}

fn int4_const(value: i32) -> Expr {
    Expr::Const(Const {
        value: ConstValue::Number(value.to_string()),
        const_type: OID_INT4,
    })
}

fn text_const(value: &str) -> Expr {
    Expr::Const(Const {
        value: ConstValue::String(value.into()),
        const_type: OID_TEXT,
    })
}

fn sort_key(expr: Expr, ascending: bool, nulls_first: bool) -> SortGroupClause {
    SortGroupClause {
        expr,
        ascending,
        nulls_first,
    }
}

fn scan(relation_oid: Oid, rte: usize, schema: &[PlanColumn]) -> Plan {
    Plan::SeqScan(SeqScan {
        rte_index: rte,
        alias: "r".into(),
        relation_name: "r".into(),
        relation_oid,
        filter: None,
        parallel_aware: false,
        schema: schema.to_vec(),
        stats: stats(),
    })
}

fn run(executor: &Executor, plan: &Plan) -> Vec<Vec<Datum>> {
    executor
        .execute(plan)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect()
}

fn sorted(mut rows: Vec<Vec<Datum>>) -> Vec<Vec<Datum>> {
    rows.sort_by_key(|row| format!("{row:?}"));
    rows
}

fn join_schema() -> Vec<PlanColumn> {
    let mut schema = main_schema();
    schema.extend(right_schema());
    schema
}

fn join_plan() -> Plan {
    Plan::HashJoin(HashJoin {
        build: Box::new(scan(right_oid(), 2, &right_schema())),
        probe: Box::new(scan(main_oid(), 1, &main_schema())),
        join_type: JoinType::Inner,
        hash_condition: vec![(var(1, 1, "id", OID_INT4), var(2, 1, "fk", OID_INT4))],
        join_filter: None,
        null_aware: false,
        parallel_aware: false,
        schema: join_schema(),
        stats: stats(),
    })
}

fn agg(name: &str, args: Vec<Expr>, star: bool, result_type: u32) -> Expr {
    Expr::Aggregate(AggregateExpr {
        name: name.into(),
        args,
        distinct: false,
        filter: None,
        order_by: Vec::new(),
        star,
        within_group: Vec::new(),
        result_type,
    })
}

fn aggregate_plan() -> Plan {
    Plan::HashAggregate(HashAggregate {
        input: Box::new(scan(main_oid(), 1, &main_schema())),
        group_by: vec![var(1, 2, "grp", OID_TEXT)],
        aggregates: vec![
            agg("count", Vec::new(), true, OID_INT8),
            agg("sum", vec![var(1, 3, "value", OID_INT4)], false, OID_INT8),
            agg("min", vec![var(1, 3, "value", OID_INT4)], false, OID_INT4),
            agg("max", vec![var(1, 3, "value", OID_INT4)], false, OID_INT4),
        ],
        schema: vec![
            column("grp", OID_TEXT),
            column("count", OID_INT8),
            column("sum", OID_INT8),
            column("min", OID_INT4),
            column("max", OID_INT4),
        ],
        stats: stats(),
    })
}

// ---------------------------------------------------------------------------
// Parallel hash join
// ---------------------------------------------------------------------------

#[test]
fn parallel_hash_join_equals_serial_as_multiset() {
    let plan = join_plan();
    let serial = run(&executor_with(0, None, 16), &plan);
    let parallel = run(&executor_with(4, None, 16), &plan);
    assert_eq!(sorted(serial), sorted(parallel));
}

#[test]
fn parallel_hash_join_is_deterministic() {
    let plan = join_plan();
    let serial = run(&executor_with(0, None, 16), &plan);
    let parallel = run(&executor_with(4, None, 16), &plan);
    assert_eq!(serial, parallel);
}

#[test]
fn parallel_hash_join_worker_counts_agree() {
    let plan = join_plan();
    assert_eq!(
        run(&executor_with(1, None, 16), &plan),
        run(&executor_with(4, None, 16), &plan)
    );
}

#[test]
fn parallel_hash_join_under_sort_is_ordered() {
    let join = join_plan();
    let plan = Plan::Sort(Sort {
        input: Box::new(join),
        sort_keys: vec![sort_key(var(1, 3, "value", OID_INT4), false, true)],
        schema: join_schema(),
        stats: stats(),
    });
    assert_eq!(
        run(&executor_with(0, None, 16), &plan),
        run(&executor_with(4, None, 16), &plan)
    );
}

// ---------------------------------------------------------------------------
// Parallel hash aggregate
// ---------------------------------------------------------------------------

#[test]
fn parallel_hash_aggregate_equals_in_memory() {
    let plan = aggregate_plan();
    let serial = run(&executor_with(0, None, 16), &plan);
    let parallel = run(&executor_with(4, None, 16), &plan);
    assert_eq!(serial, parallel);
}

#[test]
fn parallel_hash_aggregate_worker_counts_agree() {
    let plan = aggregate_plan();
    assert_eq!(
        run(&executor_with(1, None, 16), &plan),
        run(&executor_with(4, None, 16), &plan)
    );
}

#[test]
fn parallel_hash_aggregate_spills_under_tiny_work_mem() {
    let plan = aggregate_plan();
    let in_memory = sorted(run(&executor_with(0, None, 16), &plan));
    let spilled = sorted(run(&executor_with(4, Some(5_000), 8), &plan));
    assert_eq!(in_memory, spilled);
}

#[test]
fn parallel_hash_aggregate_spills_in_row_mode() {
    let plan = aggregate_plan();
    let in_memory = sorted(run(&executor_with(0, None, 1), &plan));
    let spilled = sorted(run(&executor_with(4, Some(3_000), 1), &plan));
    assert_eq!(in_memory, spilled);
}

#[test]
fn parallel_hash_aggregate_falls_back_for_unsupported_aggregates() {
    let plan = Plan::HashAggregate(HashAggregate {
        input: Box::new(scan(main_oid(), 1, &main_schema())),
        group_by: vec![var(1, 2, "grp", OID_TEXT)],
        aggregates: vec![agg(
            "string_agg",
            vec![var(1, 2, "grp", OID_TEXT), text_const(",")],
            false,
            OID_TEXT,
        )],
        schema: vec![column("grp", OID_TEXT), column("agg", OID_TEXT)],
        stats: stats(),
    });
    assert_eq!(
        sorted(run(&executor_with(0, None, 16), &plan)),
        sorted(run(&executor_with(4, None, 16), &plan))
    );
}

// ---------------------------------------------------------------------------
// LIMIT ... WITH TIES
// ---------------------------------------------------------------------------

fn sorted_by(keys: Vec<SortGroupClause>) -> Plan {
    Plan::Sort(Sort {
        input: Box::new(scan(main_oid(), 1, &main_schema())),
        sort_keys: keys,
        schema: main_schema(),
        stats: stats(),
    })
}

#[test]
fn with_ties_keeps_peers_of_the_last_row() {
    let executor = executor();
    let keys = vec![sort_key(var(1, 3, "value", OID_INT4), true, false)];
    let rows = executor
        .execute_limit_with_ties(&sorted_by(keys.clone()), 1, &keys)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect::<Vec<_>>();
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|row| row[2] == Datum::Int4(0)));
}

#[test]
fn with_ties_respects_null_ordering() {
    let executor = executor();
    let nulls_last = vec![sort_key(var(1, 2, "grp", OID_TEXT), true, false)];
    let rows = executor
        .execute_limit_with_ties(&sorted_by(nulls_last.clone()), 1, &nulls_last)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect::<Vec<_>>();
    assert!(rows.iter().all(|row| !row[1].is_null()));

    let nulls_first = vec![sort_key(var(1, 2, "grp", OID_TEXT), true, true)];
    let rows = executor
        .execute_limit_with_ties(&sorted_by(nulls_first.clone()), 1, &nulls_first)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect::<Vec<_>>();
    assert!(rows.iter().all(|row| row[1].is_null()));
}

#[test]
fn with_ties_zero_limit_returns_nothing() {
    let executor = executor();
    let keys = vec![sort_key(var(1, 1, "id", OID_INT4), true, false)];
    let batches = executor
        .execute_limit_with_ties(&sorted_by(keys.clone()), 0, &keys)
        .unwrap();
    assert!(batches.is_empty());
}

// ---------------------------------------------------------------------------
// EXPLAIN ANALYZE
// ---------------------------------------------------------------------------

#[test]
fn explain_analyze_uses_planner_style_lines() {
    let executor = executor();
    let plan = Plan::Filter(Filter {
        input: Box::new(scan(main_oid(), 1, &main_schema())),
        predicate: Expr::Op {
            op: OpKind::Gt,
            left: Box::new(var(1, 1, "id", OID_INT4)),
            right: Box::new(int4_const(90)),
            result_type: OID_BOOL,
        },
        schema: main_schema(),
        stats: stats(),
    });
    let (batches, analyzed) = executor.execute_analyzed(&plan).unwrap();
    assert_eq!(batches.iter().map(Batch::len).sum::<usize>(), 9);
    let text = analyzed.render();
    assert!(text.contains("->  Seq Scan"), "{text}");
    assert!(text.contains("(cost="), "{text}");
    assert!(text.contains("(actual time="), "{text}");
    assert!(text.contains("loops=1"), "{text}");
    assert!(text.contains("Planning Time:"), "{text}");
    assert!(text.contains("Execution Time:"), "{text}");
    assert!(text.contains("Memory: peak"), "{text}");
}
