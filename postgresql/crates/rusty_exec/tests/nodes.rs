//! Tests for subquery scans, dedup, set operations, append/gather, subplans,
//! row locking and aggregate spilling.

use rusty_catalog::Oid;
use rusty_exec::{Batch, ExecConfig, ExecError, Executor, InMemoryTable};
use rusty_planner::cost::Cost;
use rusty_planner::plan::{
    AppendPlan, CreateTablePlan, Filter, InitPlan, NodeStats, Plan, PlanColumn, Project,
    ResultPlan, SeqScan, SetOpPlan, SubPlan, SubqueryScan, Unique, ValuesPlan, WindowAggPlan,
};
use rusty_planner::query::{
    AggregateExpr, AnyAllQuantifier, Const, ConstValue, Expr, JoinTree, OpKind, SelectQuery,
    SetOperationKind, SortGroupClause, SubPlanKind, TargetEntry, Var,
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

fn main_table() -> InMemoryTable {
    InMemoryTable::from_rows(
        main_schema(),
        vec![
            vec![Datum::Int4(1), Datum::Text("a".into()), Datum::Int4(10)],
            vec![Datum::Int4(2), Datum::Text("b".into()), Datum::Int4(20)],
            vec![Datum::Int4(3), Datum::Text("a".into()), Datum::Int4(30)],
            vec![Datum::Int4(4), Datum::Null, Datum::Null],
            vec![Datum::Int4(5), Datum::Text("b".into()), Datum::Int4(50)],
        ],
    )
    .unwrap()
}

fn right_table() -> InMemoryTable {
    InMemoryTable::from_rows(
        right_schema(),
        vec![
            vec![Datum::Int4(1), Datum::Text("one".into())],
            vec![Datum::Int4(3), Datum::Text("three".into())],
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
        value: ConstValue::String(value.into()),
        const_type: OID_TEXT,
    })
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

fn outer_var(varno: usize, attno: i16, name: &str, type_oid: u32) -> Expr {
    Expr::Var(Var {
        varno,
        varattno: attno,
        relation: format!("r{varno}"),
        name: name.into(),
        var_type: type_oid,
        varlevelsup: 1,
    })
}

fn compare(op: OpKind, left: Expr, right: Expr) -> Expr {
    Expr::Op {
        op,
        left: Box::new(left),
        right: Box::new(right),
        result_type: OID_BOOL,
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

fn values(rows: Vec<Vec<Expr>>, schema: Vec<PlanColumn>) -> Plan {
    Plan::Values(ValuesPlan {
        rows,
        schema,
        stats: stats(),
    })
}

fn int_values(values: &[Option<i32>], name: &str) -> Plan {
    Plan::Values(ValuesPlan {
        rows: values
            .iter()
            .map(|value| {
                vec![match value {
                    Some(value) => int4_const(*value),
                    None => Expr::Const(Const {
                        value: ConstValue::Null,
                        const_type: OID_INT4,
                    }),
                }]
            })
            .collect(),
        schema: vec![column(name, OID_INT4)],
        stats: stats(),
    })
}

fn result_plan(expr: Expr, type_oid: u32) -> Plan {
    Plan::Result(ResultPlan {
        one_row: true,
        filter: None,
        target_list: vec![TargetEntry {
            resno: 1,
            name: "result".into(),
            expr,
        }],
        schema: vec![column("result", type_oid)],
        stats: stats(),
    })
}

fn dummy_query(result_type: u32) -> SelectQuery {
    SelectQuery {
        rtable: Vec::new(),
        jointree: JoinTree::Empty,
        target_list: vec![TargetEntry {
            resno: 1,
            name: "x".into(),
            expr: Expr::Const(Const {
                value: ConstValue::Number("0".into()),
                const_type: result_type,
            }),
        }],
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
    }
}

fn init_plan(id: usize, kind: SubPlanKind, subplan: Plan, parent: Plan) -> Plan {
    Plan::InitPlan(InitPlan {
        id,
        kind,
        subplan: Box::new(subplan),
        parent: Box::new(parent),
        stats: stats(),
    })
}

fn sub_plan(id: usize, kind: SubPlanKind, subplan: Plan, params: Vec<Var>, parent: Plan) -> Plan {
    Plan::SubPlan(SubPlan {
        id,
        kind,
        subplan: Box::new(subplan),
        params,
        parent: Box::new(parent),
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

// ---------------------------------------------------------------------------
// SubqueryScan
// ---------------------------------------------------------------------------

#[test]
fn subquery_scan_delegates_and_remaps_schema() {
    let executor = executor();
    let subplan = values(
        vec![
            vec![int4_const(1), text_const("a")],
            vec![int4_const(2), text_const("b")],
        ],
        vec![column("id", OID_INT4), column("name", OID_TEXT)],
    );
    let plan = Plan::SubqueryScan(SubqueryScan {
        rte_index: 1,
        alias: "s".into(),
        subplan: Box::new(subplan),
        filter: Some(compare(
            OpKind::Gt,
            var(1, 1, "id", OID_INT4),
            int4_const(1),
        )),
        schema: vec![column("name", OID_TEXT), column("id", OID_INT4)],
        correlated: false,
        params: Vec::new(),
        stats: stats(),
    });
    let rows = run(&executor, &plan);
    assert_eq!(rows, vec![vec![Datum::Text("b".into()), Datum::Int4(2)]]);
}

// ---------------------------------------------------------------------------
// Unique
// ---------------------------------------------------------------------------

#[test]
fn unique_drops_adjacent_duplicates_on_keys() {
    let executor = executor();
    let input = values(
        vec![
            vec![int4_const(1), text_const("a")],
            vec![int4_const(1), text_const("b")],
            vec![int4_const(2), text_const("c")],
            vec![int4_const(2), text_const("d")],
            vec![int4_const(3), text_const("e")],
        ],
        vec![column("k", OID_INT4), column("v", OID_TEXT)],
    );
    let plan = Plan::Unique(Unique {
        input: Box::new(input),
        keys: vec![SortGroupClause {
            expr: var(1, 1, "k", OID_INT4),
            ascending: true,
            nulls_first: false,
        }],
        schema: vec![column("k", OID_INT4), column("v", OID_TEXT)],
        stats: stats(),
    });
    assert_eq!(
        run(&executor, &plan),
        vec![
            vec![Datum::Int4(1), Datum::Text("a".into())],
            vec![Datum::Int4(2), Datum::Text("c".into())],
            vec![Datum::Int4(3), Datum::Text("e".into())],
        ]
    );
}

#[test]
fn unique_without_keys_is_distinct_over_all_columns() {
    let executor = executor();
    let input = values(
        vec![
            vec![int4_const(1)],
            vec![int4_const(1)],
            vec![int4_const(2)],
        ],
        vec![column("k", OID_INT4)],
    );
    let plan = Plan::Unique(Unique {
        input: Box::new(input),
        keys: Vec::new(),
        schema: vec![column("k", OID_INT4)],
        stats: stats(),
    });
    assert_eq!(
        run(&executor, &plan),
        vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]
    );
}

#[test]
fn unique_keeps_nulls_as_one_peer_group() {
    let executor = executor();
    let input = int_values(&[None, None, Some(1)], "k");
    let plan = Plan::Unique(Unique {
        input: Box::new(input),
        keys: Vec::new(),
        schema: vec![column("k", OID_INT4)],
        stats: stats(),
    });
    assert_eq!(
        run(&executor, &plan),
        vec![vec![Datum::Null], vec![Datum::Int4(1)]]
    );
}

// ---------------------------------------------------------------------------
// SetOp
// ---------------------------------------------------------------------------

fn setop(
    left: &[Option<i32>],
    right: &[Option<i32>],
    op: SetOperationKind,
    all: bool,
) -> Vec<Vec<Datum>> {
    let executor = executor();
    let plan = Plan::SetOp(SetOpPlan {
        op,
        all,
        strategy: rusty_planner::plan::SetOpStrategy::Hash,
        pathkeys: Vec::new(),
        left: Box::new(int_values(left, "k")),
        right: Box::new(int_values(right, "k")),
        schema: vec![column("k", OID_INT4)],
        stats: stats(),
    });
    run(&executor, &plan)
}

fn ints(values: &[Option<i32>]) -> Vec<Datum> {
    values
        .iter()
        .map(|value| value.map_or(Datum::Null, Datum::Int4))
        .collect()
}

#[test]
fn union_and_union_all() {
    let left = [Some(1), Some(1), Some(2)];
    let right = [Some(1), Some(3), Some(3)];
    assert_eq!(
        setop(&left, &right, SetOperationKind::Union, false)
            .into_iter()
            .map(|row| row[0].clone())
            .collect::<Vec<_>>(),
        ints(&[Some(1), Some(2), Some(3)])
    );
    assert_eq!(setop(&left, &right, SetOperationKind::Union, true).len(), 6);
}

#[test]
fn intersect_and_intersect_all() {
    let left = [Some(1), Some(1), Some(2)];
    let right = [Some(1), Some(3), Some(3)];
    assert_eq!(
        setop(&left, &right, SetOperationKind::Intersect, false),
        vec![vec![Datum::Int4(1)]]
    );
    assert_eq!(
        setop(&left, &right, SetOperationKind::Intersect, true),
        vec![vec![Datum::Int4(1)]]
    );
}

#[test]
fn except_and_except_all_count_duplicates() {
    let left = [Some(1), Some(1), Some(2)];
    let right = [Some(1), Some(3), Some(3)];
    assert_eq!(
        setop(&left, &right, SetOperationKind::Except, false),
        vec![vec![Datum::Int4(2)]]
    );
    assert_eq!(
        setop(&left, &right, SetOperationKind::Except, true),
        vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]
    );
}

#[test]
fn setop_treats_nulls_as_equal() {
    let left = [None, Some(1)];
    let right = [None];
    assert_eq!(
        setop(&left, &right, SetOperationKind::Intersect, false),
        vec![vec![Datum::Null]]
    );
    assert_eq!(
        setop(&left, &right, SetOperationKind::Except, false),
        vec![vec![Datum::Int4(1)]]
    );
}

#[test]
fn set_operation_is_batch_size_invariant() {
    let plan = Plan::SetOp(SetOpPlan {
        op: SetOperationKind::Union,
        all: true,
        strategy: rusty_planner::plan::SetOpStrategy::Hash,
        pathkeys: Vec::new(),
        left: Box::new(int_values(&[Some(1), Some(1), Some(2)], "k")),
        right: Box::new(int_values(&[Some(1), Some(3)], "k")),
        schema: vec![column("k", OID_INT4)],
        stats: stats(),
    });
    let mut row_mode = Executor::with_config(ExecConfig::row_mode());
    row_mode.add_in_memory_table(main_oid(), main_table());
    let mut vector_mode = Executor::with_config(ExecConfig::with_batch_size(1024));
    vector_mode.add_in_memory_table(main_oid(), main_table());
    assert_eq!(run(&row_mode, &plan), run(&vector_mode, &plan));
}

// ---------------------------------------------------------------------------
// Append / Gather / LockRows
// ---------------------------------------------------------------------------

fn two_inputs() -> (Plan, Plan) {
    (
        int_values(&[Some(1), Some(2)], "k"),
        int_values(&[Some(3), Some(4)], "k"),
    )
}

#[test]
fn append_interleaves_batches_round_robin() {
    let (left, right) = two_inputs();
    let plan = Plan::Append(AppendPlan {
        inputs: vec![left, right],
        schema: vec![column("k", OID_INT4)],
        stats: stats(),
    });
    let mut row_mode = Executor::with_config(ExecConfig::row_mode());
    row_mode.add_in_memory_table(main_oid(), main_table());
    let rows = run(&row_mode, &plan)
        .into_iter()
        .map(|row| row[0].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        vec![
            Datum::Int4(1),
            Datum::Int4(3),
            Datum::Int4(2),
            Datum::Int4(4)
        ]
    );
}

#[test]
fn gather_runs_children_sequentially() {
    let executor = executor();
    let (left, right) = two_inputs();
    let rows = executor
        .execute_gather(&[left, right])
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .map(|row| row[0].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        vec![
            Datum::Int4(1),
            Datum::Int4(2),
            Datum::Int4(3),
            Datum::Int4(4)
        ]
    );
}

#[test]
fn lock_rows_acquires_rows() {
    let executor = executor();
    let mut node = executor
        .lock_rows(&scan(main_oid(), 1, &main_schema()))
        .unwrap();
    let mut rows = 0;
    while let Some(batch) = node.next_batch() {
        rows += batch.unwrap().len();
    }
    assert_eq!(rows, 5);
}

#[test]
fn planner_window_agg_stub_is_a_pass_through() {
    let executor = executor();
    let plan = Plan::WindowAgg(WindowAggPlan {
        input: Box::new(int_values(&[Some(1), Some(2)], "k")),
        partition_by: Vec::new(),
        order_by: Vec::new(),
        functions: Vec::new(),
        schema: vec![column("k", OID_INT4)],
        stats: stats(),
    });
    assert_eq!(run(&executor, &plan).len(), 2);
}

#[test]
fn create_table_is_not_a_query_executor_operation() {
    let executor = executor();
    let plan = Plan::CreateTable(CreateTablePlan {
        relation_name: "t".into(),
        namespace_name: "public".into(),
        access_method: "heap".into(),
        columns: main_schema(),
        stats: stats(),
    });
    let error = executor.execute(&plan).unwrap_err();
    assert_eq!(error.sqlstate(), "0A000");
}

// ---------------------------------------------------------------------------
// InitPlan / SubPlan
// ---------------------------------------------------------------------------

#[test]
fn init_plan_scalar_runs_once_and_caches() {
    let executor = executor();
    let subplan = result_plan(int4_const(42), OID_INT4);
    let parent = result_plan(
        Expr::ScalarSubquery(Box::new(dummy_query(OID_INT4))),
        OID_INT4,
    );
    let plan = init_plan(1, SubPlanKind::Scalar, subplan, parent);
    assert_eq!(run(&executor, &plan), vec![vec![Datum::Int4(42)]]);
}

#[test]
fn scalar_subquery_rejects_multiple_rows() {
    let executor = executor();
    let subplan = int_values(&[Some(1), Some(2)], "k");
    let parent = result_plan(
        Expr::ScalarSubquery(Box::new(dummy_query(OID_INT4))),
        OID_INT4,
    );
    let plan = init_plan(1, SubPlanKind::Scalar, subplan, parent);
    let error = executor.execute(&plan).unwrap_err();
    assert!(matches!(error, ExecError::Plan(_)));
}

#[test]
fn init_plan_exists_and_in() {
    let executor = executor();
    let parent = result_plan(Expr::Exists(Box::new(dummy_query(OID_BOOL))), OID_BOOL);
    let plan = init_plan(1, SubPlanKind::Exists, int_values(&[Some(1)], "k"), parent);
    assert_eq!(run(&executor, &plan), vec![vec![Datum::Bool(true)]]);

    let parent = result_plan(
        Expr::InSubquery {
            expr: Box::new(int4_const(2)),
            subquery: Box::new(dummy_query(OID_INT4)),
            negated: false,
        },
        OID_BOOL,
    );
    let plan = init_plan(
        1,
        SubPlanKind::In,
        int_values(&[Some(1), Some(2)], "k"),
        parent,
    );
    assert_eq!(run(&executor, &plan), vec![vec![Datum::Bool(true)]]);
}

#[test]
fn in_subquery_null_semantics() {
    let executor = executor();
    let cases: Vec<(Expr, Option<bool>, Vec<Option<i32>>)> = vec![
        (
            Expr::InSubquery {
                expr: Box::new(int4_const(2)),
                subquery: Box::new(dummy_query(OID_INT4)),
                negated: false,
            },
            None,
            vec![Some(1), None],
        ),
        (
            Expr::InSubquery {
                expr: Box::new(int4_const(1)),
                subquery: Box::new(dummy_query(OID_INT4)),
                negated: true,
            },
            Some(false),
            vec![Some(1), None],
        ),
        (
            Expr::InSubquery {
                expr: Box::new(int4_const(3)),
                subquery: Box::new(dummy_query(OID_INT4)),
                negated: true,
            },
            None,
            vec![Some(1), None],
        ),
        (
            Expr::InSubquery {
                expr: Box::new(int4_const(3)),
                subquery: Box::new(dummy_query(OID_INT4)),
                negated: true,
            },
            Some(true),
            vec![Some(1), Some(2)],
        ),
        (
            Expr::InSubquery {
                expr: Box::new(Expr::Const(Const {
                    value: ConstValue::Null,
                    const_type: OID_INT4,
                })),
                subquery: Box::new(dummy_query(OID_INT4)),
                negated: false,
            },
            None,
            vec![Some(1)],
        ),
    ];
    for (expr, expected, rows) in cases {
        let parent = result_plan(expr, OID_BOOL);
        let plan = init_plan(1, SubPlanKind::In, int_values(&rows, "k"), parent);
        let actual = run(&executor, &plan);
        let value = actual[0][0].clone();
        match expected {
            None => assert!(value.is_null(), "expected NULL, got {value:?}"),
            Some(expected) => assert_eq!(value, Datum::Bool(expected)),
        }
    }
}

#[test]
fn correlated_subplan_binds_outer_rows() {
    let executor = executor();
    let outer = outer_var(1, 1, "id", OID_INT4);
    let subplan = Plan::Filter(Filter {
        input: Box::new(scan(right_oid(), 2, &right_schema())),
        predicate: compare(OpKind::Eq, var(2, 1, "fk", OID_INT4), outer.clone()),
        schema: right_schema(),
        stats: stats(),
    });
    let parent = Plan::Project(Project {
        input: Box::new(scan(main_oid(), 1, &main_schema())),
        target_list: vec![TargetEntry {
            resno: 1,
            name: "matched".into(),
            expr: Expr::Exists(Box::new(dummy_query(OID_BOOL))),
        }],
        schema: vec![column("matched", OID_BOOL)],
        stats: stats(),
    });
    let plan = sub_plan(
        1,
        SubPlanKind::Exists,
        subplan,
        vec![match outer {
            Expr::Var(var) => var,
            _ => unreachable!(),
        }],
        parent,
    );
    let rows = run(&executor, &plan);
    assert_eq!(
        rows,
        vec![
            vec![Datum::Bool(true)],
            vec![Datum::Bool(false)],
            vec![Datum::Bool(true)],
            vec![Datum::Bool(false)],
            vec![Datum::Bool(true)],
        ]
    );
}

#[test]
fn any_and_all_semantics_with_nulls() {
    let executor = executor();
    let cases = [
        (
            2,
            OpKind::Eq,
            vec![Some(1), Some(2), None],
            SubPlanKind::Any,
            Some(true),
        ),
        (
            3,
            OpKind::Eq,
            vec![Some(1), Some(2), None],
            SubPlanKind::Any,
            None,
        ),
        (
            3,
            OpKind::Eq,
            vec![Some(1), Some(2)],
            SubPlanKind::Any,
            Some(false),
        ),
        (
            2,
            OpKind::Eq,
            vec![Some(2), Some(2)],
            SubPlanKind::All,
            Some(true),
        ),
        (
            2,
            OpKind::Eq,
            vec![Some(2), Some(3)],
            SubPlanKind::All,
            Some(false),
        ),
        (
            3,
            OpKind::Eq,
            vec![Some(1), None],
            SubPlanKind::All,
            Some(false),
        ),
        (3, OpKind::Eq, vec![Some(3), None], SubPlanKind::All, None),
    ];
    for (value, op, rows, kind, expected) in cases {
        let quantifier = if kind == SubPlanKind::Any {
            AnyAllQuantifier::Any
        } else {
            AnyAllQuantifier::All
        };
        let parent = result_plan(
            Expr::AnyAllSubquery {
                op,
                quantifier,
                left: Box::new(int4_const(value)),
                subquery: Box::new(dummy_query(OID_INT4)),
            },
            OID_BOOL,
        );
        let plan = init_plan(1, kind, int_values(&rows, "k"), parent);
        let actual = run(&executor, &plan)[0][0].clone();
        match expected {
            None => assert!(actual.is_null(), "expected NULL, got {actual:?}"),
            Some(expected) => assert_eq!(actual, Datum::Bool(expected)),
        }
    }
}

// ---------------------------------------------------------------------------
// Aggregate spill
// ---------------------------------------------------------------------------

fn big_table() -> InMemoryTable {
    let schema = vec![column("g", OID_INT4), column("v", OID_INT4)];
    let rows: Vec<Vec<Datum>> = (0..400)
        .map(|index| vec![Datum::Int4(index % 50), Datum::Int4(index)])
        .collect();
    InMemoryTable::from_rows(schema, rows).unwrap()
}

fn aggregate_plan() -> Plan {
    Plan::HashAggregate(rusty_planner::plan::HashAggregate {
        input: Box::new(scan(
            main_oid(),
            1,
            &[column("g", OID_INT4), column("v", OID_INT4)],
        )),
        group_by: vec![var(1, 1, "g", OID_INT4)],
        aggregates: vec![
            pk("count", Vec::new(), false, None, true, OID_INT8),
            pk(
                "sum",
                vec![var(1, 2, "v", OID_INT4)],
                false,
                None,
                false,
                OID_INT8,
            ),
        ],
        schema: vec![
            column("g", OID_INT4),
            column("count", OID_INT8),
            column("sum", OID_INT8),
        ],
        stats: stats(),
    })
}

fn pk(
    name: &str,
    args: Vec<Expr>,
    distinct: bool,
    filter: Option<Expr>,
    star: bool,
    result_type: u32,
) -> Expr {
    Expr::Aggregate(AggregateExpr {
        name: name.into(),
        args,
        distinct,
        filter: filter.map(Box::new),
        order_by: Vec::new(),
        star,
        within_group: Vec::new(),
        result_type,
    })
}

fn aggregate_executor(batch_size: usize, work_mem: Option<usize>) -> Executor {
    let mut executor = Executor::with_config(ExecConfig {
        batch_size,
        work_mem,
        ..ExecConfig::default()
    });
    executor.add_in_memory_table(main_oid(), big_table());
    executor
}

#[test]
fn aggregate_spill_matches_in_memory() {
    let plan = aggregate_plan();
    let in_memory = sorted(run(&aggregate_executor(10, None), &plan));
    let spilled = sorted(run(&aggregate_executor(10, Some(5_000)), &plan));
    assert_eq!(in_memory.len(), 50);
    assert_eq!(in_memory, spilled);
}

#[test]
fn aggregate_spill_is_batch_size_invariant() {
    let plan = aggregate_plan();
    let row_mode = sorted(run(&aggregate_executor(1, Some(5_000)), &plan));
    let batched = sorted(run(&aggregate_executor(10, Some(5_000)), &plan));
    assert_eq!(row_mode, batched);
}

#[test]
fn aggregate_spill_memory_limit_is_a_clean_error() {
    let plan = aggregate_plan();
    let error = aggregate_executor(10, Some(1)).execute(&plan).unwrap_err();
    assert!(matches!(error, ExecError::OutOfMemory { .. }));
}
