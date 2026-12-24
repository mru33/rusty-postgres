//! Executor correctness coverage for DML, recursion, ordered-set aggregates
//! and expression evaluation edge cases.

use rusty_catalog::Oid;
use rusty_exec::{
    Batch, ExecConfig, ExecError, Executor, InMemoryTable, MergeAction, MergePlan, MergeWhen,
};
use rusty_planner::cost::Cost;
use rusty_planner::plan::{
    DeletePlan, Filter, HashAggregate, HashJoin, InsertPlan, NodeStats, Plan, PlanColumn,
    ResultPlan, SeqScan, SetOpPlan, UpdatePlan, ValuesPlan,
};
use rusty_planner::query::{
    AggregateExpr, Assignment, Const, ConstValue, Expr, JoinType, OnConflictAction, OnConflictPlan,
    OnConflictTarget, OpKind, ResolvedColumn, SetOperationKind, SortGroupClause, TargetEntry, Var,
};
use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT4_ARRAY, OID_INT8, OID_NUMERIC, OID_TEXT,
};

const TARGET: u32 = 16_384;
const SOURCE: u32 = 16_385;
const EXTRA: u32 = 20_000;

fn target_oid() -> Oid {
    Oid::new(TARGET)
}

fn source_oid() -> Oid {
    Oid::new(SOURCE)
}

fn extra_oid() -> Oid {
    Oid::new(EXTRA)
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

fn source_schema() -> Vec<PlanColumn> {
    vec![column("fk", OID_INT4), column("label", OID_TEXT)]
}

fn source_table() -> InMemoryTable {
    InMemoryTable::from_rows(
        source_schema(),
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

fn int4_const(value: i32) -> Expr {
    Expr::Const(Const {
        value: ConstValue::Number(value.to_string()),
        const_type: OID_INT4,
    })
}

fn int4_typed_const(value: i32, type_oid: u32) -> Expr {
    Expr::Const(Const {
        value: ConstValue::Number(value.to_string()),
        const_type: type_oid,
    })
}

fn float8_const(value: &str) -> Expr {
    Expr::Const(Const {
        value: ConstValue::Number(value.to_owned()),
        const_type: OID_FLOAT8,
    })
}

fn text_const(value: &str) -> Expr {
    Expr::Const(Const {
        value: ConstValue::String(value.to_owned()),
        const_type: OID_TEXT,
    })
}

fn null_const(type_oid: u32) -> Expr {
    Expr::Const(Const {
        value: ConstValue::Null,
        const_type: type_oid,
    })
}

fn var(varno: usize, attno: i16, name: &str, type_oid: u32) -> Expr {
    Expr::Var(Var {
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

fn target(resno: usize, name: &str, expr: Expr) -> TargetEntry {
    TargetEntry {
        resno,
        name: name.to_owned(),
        expr,
    }
}

fn resolved(attnum: i16, name: &str, type_oid: u32) -> ResolvedColumn {
    ResolvedColumn {
        name: name.to_owned(),
        attnum,
        type_oid,
        not_null: false,
        hidden_from_star: false,
    }
}

fn scan(relation_oid: Oid, rte: usize, schema: &[PlanColumn]) -> Plan {
    Plan::SeqScan(SeqScan {
        rte_index: rte,
        alias: "t".into(),
        relation_name: "t".into(),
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

fn run(executor: &Executor, plan: &Plan) -> Vec<Vec<Datum>> {
    executor
        .execute(plan)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect()
}

fn run_error(executor: &Executor, plan: &Plan) -> ExecError {
    executor.execute(plan).unwrap_err()
}

// ---------------------------------------------------------------------------
// ON CONFLICT
// ---------------------------------------------------------------------------

fn insert_plan(
    source_rows: Vec<Vec<Expr>>,
    on_conflict: Option<OnConflictPlan>,
    returning: Vec<TargetEntry>,
) -> Plan {
    Plan::Insert(InsertPlan {
        relation_name: "t".into(),
        relation_oid: target_oid(),
        columns: main_schema(),
        source: Box::new(values(source_rows, main_schema())),
        on_conflict,
        returning,
        stats: stats(),
    })
}

fn conflict_id(
    target_oid: Option<Vec<ResolvedColumn>>,
    action: OnConflictAction,
) -> OnConflictPlan {
    OnConflictPlan {
        target: target_oid.map(OnConflictTarget::Columns),
        action,
    }
}

fn id_target() -> Option<Vec<ResolvedColumn>> {
    Some(vec![resolved(1, "id", OID_INT4)])
}

fn returning_id_grp_value() -> Vec<TargetEntry> {
    vec![
        target(1, "id", var(1, 1, "id", OID_INT4)),
        target(2, "grp", var(1, 2, "grp", OID_TEXT)),
        target(3, "value", var(1, 3, "value", OID_INT4)),
    ]
}

#[test]
fn on_conflict_do_nothing_skips_conflicting_rows() {
    let table = main_table();
    let mut executor = Executor::new();
    executor.add_in_memory_table(target_oid(), table.clone());
    let plan = insert_plan(
        vec![vec![int4_const(2), text_const("z"), int4_const(99)]],
        Some(conflict_id(id_target(), OnConflictAction::DoNothing)),
        returning_id_grp_value(),
    );
    let rows = run(&executor, &plan);
    assert!(rows.is_empty());
    assert_eq!(table.rows().len(), 5);
    assert_eq!(
        table.rows()[1],
        vec![Datum::Int4(2), Datum::Text("b".into()), Datum::Int4(20)]
    );
}

#[test]
fn on_conflict_do_update_uses_excluded_and_target_columns() {
    let table = main_table();
    let mut executor = Executor::new();
    executor.add_in_memory_table(target_oid(), table.clone());
    let action = OnConflictAction::DoUpdate {
        assignments: vec![
            Assignment {
                column: resolved(2, "grp", OID_TEXT),
                value: var(2, 2, "grp", OID_TEXT),
            },
            Assignment {
                column: resolved(3, "value", OID_INT4),
                value: op(
                    OpKind::Add,
                    var(1, 3, "value", OID_INT4),
                    var(2, 3, "value", OID_INT4),
                    OID_INT4,
                ),
            },
        ],
        where_clause: Some(op(
            OpKind::Gt,
            var(2, 3, "value", OID_INT4),
            int4_const(0),
            OID_BOOL,
        )),
    };
    let plan = insert_plan(
        vec![vec![int4_const(2), text_const("z"), int4_const(99)]],
        Some(conflict_id(id_target(), action)),
        returning_id_grp_value(),
    );
    let rows = run(&executor, &plan);
    assert_eq!(
        rows,
        vec![vec![
            Datum::Int4(2),
            Datum::Text("z".into()),
            Datum::Int4(119)
        ]]
    );
    assert_eq!(
        table.rows()[1],
        vec![Datum::Int4(2), Datum::Text("z".into()), Datum::Int4(119)]
    );
}

#[test]
fn on_conflict_do_update_where_false_changes_nothing() {
    let table = main_table();
    let mut executor = Executor::new();
    executor.add_in_memory_table(target_oid(), table.clone());
    let action = OnConflictAction::DoUpdate {
        assignments: vec![Assignment {
            column: resolved(3, "value", OID_INT4),
            value: var(2, 3, "value", OID_INT4),
        }],
        where_clause: Some(op(
            OpKind::Gt,
            var(2, 3, "value", OID_INT4),
            int4_const(1000),
            OID_BOOL,
        )),
    };
    let plan = insert_plan(
        vec![vec![int4_const(2), text_const("z"), int4_const(99)]],
        Some(conflict_id(id_target(), action)),
        returning_id_grp_value(),
    );
    assert!(run(&executor, &plan).is_empty());
    assert_eq!(table.rows(), main_table().rows());
}

#[test]
fn on_conflict_do_update_inserts_non_conflicting_rows() {
    let table = main_table();
    let mut executor = Executor::new();
    executor.add_in_memory_table(target_oid(), table.clone());
    let action = OnConflictAction::DoUpdate {
        assignments: vec![Assignment {
            column: resolved(3, "value", OID_INT4),
            value: var(2, 3, "value", OID_INT4),
        }],
        where_clause: None,
    };
    let plan = insert_plan(
        vec![vec![int4_const(6), text_const("c"), int4_const(60)]],
        Some(conflict_id(id_target(), action)),
        returning_id_grp_value(),
    );
    let rows = run(&executor, &plan);
    assert_eq!(
        rows,
        vec![vec![
            Datum::Int4(6),
            Datum::Text("c".into()),
            Datum::Int4(60)
        ]]
    );
    assert_eq!(table.rows().len(), 6);
}

#[test]
fn on_conflict_do_update_rejects_duplicate_proposed_keys() {
    let mut executor = Executor::new();
    executor.add_in_memory_table(target_oid(), main_table());
    let action = OnConflictAction::DoUpdate {
        assignments: vec![Assignment {
            column: resolved(3, "value", OID_INT4),
            value: var(2, 3, "value", OID_INT4),
        }],
        where_clause: None,
    };
    let plan = insert_plan(
        vec![
            vec![int4_const(7), text_const("x"), int4_const(1)],
            vec![int4_const(7), text_const("y"), int4_const(2)],
        ],
        Some(conflict_id(id_target(), action)),
        returning_id_grp_value(),
    );
    let error = run_error(&executor, &plan);
    assert_eq!(error.sqlstate(), "21000");
    assert!(
        error
            .to_string()
            .contains("ON CONFLICT DO UPDATE command cannot affect row a second time")
    );
}

#[test]
fn on_conflict_do_nothing_keeps_one_of_duplicate_proposed_keys() {
    let table = main_table();
    let mut executor = Executor::new();
    executor.add_in_memory_table(target_oid(), table.clone());
    let plan = insert_plan(
        vec![
            vec![int4_const(7), text_const("x"), int4_const(1)],
            vec![int4_const(7), text_const("y"), int4_const(2)],
        ],
        Some(conflict_id(id_target(), OnConflictAction::DoNothing)),
        returning_id_grp_value(),
    );
    let rows = run(&executor, &plan);
    assert_eq!(
        rows,
        vec![vec![
            Datum::Int4(7),
            Datum::Text("x".into()),
            Datum::Int4(1)
        ]]
    );
    assert_eq!(table.rows().len(), 6);
}

// ---------------------------------------------------------------------------
// MERGE atomicity and RETURNING
// ---------------------------------------------------------------------------

fn merge_executor(target_table: InMemoryTable, source_table: InMemoryTable) -> Executor {
    let mut executor = Executor::new();
    executor.add_in_memory_table(target_oid(), target_table);
    executor.register_provider(source_oid(), source_table);
    executor
}

fn merge_table(values: Vec<Vec<Datum>>) -> InMemoryTable {
    InMemoryTable::from_rows(main_schema(), values).unwrap()
}

fn merge_plan(whens: Vec<MergeWhen>, returning: Vec<TargetEntry>) -> MergePlan {
    MergePlan {
        target: scan(target_oid(), 1, &main_schema()),
        relation_oid: target_oid(),
        source: scan(source_oid(), 2, &main_schema()),
        on: op(
            OpKind::Eq,
            var(1, 1, "id", OID_INT4),
            var(2, 1, "id", OID_INT4),
            OID_BOOL,
        ),
        whens,
        returning,
    }
}

#[test]
fn merge_duplicate_source_reports_cardinality_violation() {
    let target_table = merge_table(vec![vec![
        Datum::Int4(1),
        Datum::Text("a".into()),
        Datum::Int4(10),
    ]]);
    let executor = merge_executor(
        target_table.clone(),
        merge_table(vec![
            vec![Datum::Int4(1), Datum::Text("b".into()), Datum::Int4(100)],
            vec![Datum::Int4(1), Datum::Text("c".into()), Datum::Int4(111)],
        ]),
    );
    let plan = merge_plan(
        vec![MergeWhen {
            matched: true,
            condition: None,
            action: MergeAction::Update(vec![Assignment {
                column: resolved(3, "value", OID_INT4),
                value: var(2, 3, "value", OID_INT4),
            }]),
        }],
        returning_id_grp_value(),
    );
    let error = executor.execute_merge(&plan).unwrap_err();
    assert_eq!(error.sqlstate(), "21000");
    assert_eq!(
        error.to_string(),
        "MERGE command cannot affect row a second time"
    );
}

#[test]
fn merge_returning_reports_every_action() {
    let executor = merge_executor(
        main_table(),
        merge_table(vec![
            vec![Datum::Int4(1), Datum::Text("a".into()), Datum::Int4(100)],
            vec![Datum::Int4(2), Datum::Text("b".into()), Datum::Int4(20)],
            vec![Datum::Int4(6), Datum::Text("c".into()), Datum::Int4(60)],
        ]),
    );
    let plan = merge_plan(
        vec![
            MergeWhen {
                matched: true,
                condition: None,
                action: MergeAction::Update(vec![Assignment {
                    column: resolved(3, "value", OID_INT4),
                    value: var(2, 3, "value", OID_INT4),
                }]),
            },
            MergeWhen {
                matched: false,
                condition: None,
                action: MergeAction::Insert(vec![
                    target(1, "id", var(2, 1, "id", OID_INT4)),
                    target(2, "grp", var(2, 2, "grp", OID_TEXT)),
                    target(3, "value", var(2, 3, "value", OID_INT4)),
                ]),
            },
        ],
        returning_id_grp_value(),
    );
    let rows: Vec<Vec<Datum>> = executor
        .execute_merge(&plan)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect();
    assert_eq!(
        rows,
        vec![
            vec![Datum::Int4(1), Datum::Text("a".into()), Datum::Int4(100)],
            vec![Datum::Int4(2), Datum::Text("b".into()), Datum::Int4(20)],
            vec![Datum::Int4(6), Datum::Text("c".into()), Datum::Int4(60)],
        ]
    );
}

// ---------------------------------------------------------------------------
// UPDATE FROM / DELETE USING
// ---------------------------------------------------------------------------

fn update_from_plan(join: Plan) -> Plan {
    Plan::Update(UpdatePlan {
        relation_name: "t".into(),
        relation_oid: target_oid(),
        assignments: vec![
            Assignment {
                column: resolved(2, "grp", OID_TEXT),
                value: var(2, 2, "grp", OID_TEXT),
            },
            Assignment {
                column: resolved(3, "value", OID_INT4),
                value: op(
                    OpKind::Add,
                    var(1, 3, "value", OID_INT4),
                    int4_const(1),
                    OID_INT4,
                ),
            },
        ],
        input: Box::new(join),
        returning: vec![
            target(1, "id", var(1, 1, "id", OID_INT4)),
            target(2, "grp", var(1, 2, "grp", OID_TEXT)),
        ],
        stats: stats(),
    })
}

fn join_schema() -> Vec<PlanColumn> {
    let mut schema = main_schema();
    schema.extend(source_schema());
    schema
}

fn nested_loop_update_input() -> Plan {
    Plan::NestedLoopJoin(rusty_planner::plan::NestedLoopJoin {
        left: Box::new(scan(target_oid(), 1, &main_schema())),
        right: Box::new(scan(source_oid(), 2, &source_schema())),
        join_type: JoinType::Inner,
        condition: Some(op(
            OpKind::Eq,
            var(1, 1, "id", OID_INT4),
            var(2, 1, "fk", OID_INT4),
            OID_BOOL,
        )),
        schema: join_schema(),
        stats: stats(),
    })
}

fn hash_update_input() -> Plan {
    Plan::HashJoin(HashJoin {
        build: Box::new(scan(source_oid(), 2, &source_schema())),
        probe: Box::new(scan(target_oid(), 1, &main_schema())),
        join_type: JoinType::Inner,
        hash_condition: vec![(var(1, 1, "id", OID_INT4), var(2, 1, "fk", OID_INT4))],
        join_filter: None,
        null_aware: false,
        parallel_aware: false,
        schema: join_schema(),
        stats: stats(),
    })
}

#[test]
fn update_from_multiple_matches_updates_each_target_once() {
    for input in [nested_loop_update_input(), hash_update_input()] {
        let table = main_table();
        let mut executor = Executor::new();
        executor.add_in_memory_table(target_oid(), table.clone());
        executor.register_provider(source_oid(), source_table());
        let rows = run(&executor, &update_from_plan(input));
        assert_eq!(rows.len(), 3);
        let stored = table.rows();
        assert_eq!(stored[0][2], Datum::Int4(11));
        assert_eq!(stored[2][2], Datum::Int4(31));
        assert_eq!(stored[4][2], Datum::Int4(51));
    }
}

fn duplicate_target_schema() -> Vec<PlanColumn> {
    vec![column("grp", OID_TEXT), column("value", OID_INT4)]
}

fn duplicate_source_schema() -> Vec<PlanColumn> {
    vec![column("grp", OID_TEXT), column("inc", OID_INT4)]
}

fn duplicate_update_plan() -> Plan {
    let mut join_schema = duplicate_target_schema();
    join_schema.extend(duplicate_source_schema());
    let join = Plan::NestedLoopJoin(rusty_planner::plan::NestedLoopJoin {
        left: Box::new(scan(extra_oid(), 1, &duplicate_target_schema())),
        right: Box::new(scan(source_oid(), 2, &duplicate_source_schema())),
        join_type: JoinType::Inner,
        condition: Some(op(
            OpKind::Eq,
            var(1, 1, "grp", OID_TEXT),
            var(2, 1, "grp", OID_TEXT),
            OID_BOOL,
        )),
        schema: join_schema,
        stats: stats(),
    });
    Plan::Update(UpdatePlan {
        relation_name: "t".into(),
        relation_oid: extra_oid(),
        assignments: vec![Assignment {
            column: resolved(2, "value", OID_INT4),
            value: var(2, 2, "inc", OID_INT4),
        }],
        input: Box::new(join),
        returning: vec![
            target(1, "grp", var(1, 1, "grp", OID_TEXT)),
            target(2, "value", var(1, 2, "value", OID_INT4)),
        ],
        stats: stats(),
    })
}

#[test]
fn update_from_uses_tuple_identity_for_equal_target_rows() {
    let table = InMemoryTable::from_rows(
        duplicate_target_schema(),
        vec![
            vec![Datum::Text("a".into()), Datum::Int4(0)],
            vec![Datum::Text("a".into()), Datum::Int4(0)],
            vec![Datum::Text("b".into()), Datum::Int4(0)],
        ],
    )
    .unwrap();
    let source = InMemoryTable::from_rows(
        duplicate_source_schema(),
        vec![
            vec![Datum::Text("a".into()), Datum::Int4(10)],
            vec![Datum::Text("a".into()), Datum::Int4(20)],
        ],
    )
    .unwrap();
    let mut executor = Executor::new();
    executor.add_in_memory_table(extra_oid(), table.clone());
    executor.register_provider(source_oid(), source);
    let rows = run(&executor, &duplicate_update_plan());
    assert_eq!(rows.len(), 2);
    assert_eq!(
        table.rows(),
        vec![
            vec![Datum::Text("a".into()), Datum::Int4(10)],
            vec![Datum::Text("a".into()), Datum::Int4(10)],
            vec![Datum::Text("b".into()), Datum::Int4(0)],
        ]
    );
}

fn delete_using_plan(join: Plan) -> Plan {
    Plan::Delete(DeletePlan {
        relation_name: "t".into(),
        relation_oid: extra_oid(),
        input: Box::new(join),
        returning: vec![target(1, "grp", var(1, 1, "grp", OID_TEXT))],
        stats: stats(),
    })
}

#[test]
fn delete_using_multiple_matches_deletes_each_target_once() {
    let table = InMemoryTable::from_rows(
        duplicate_target_schema(),
        vec![
            vec![Datum::Text("a".into()), Datum::Int4(0)],
            vec![Datum::Text("a".into()), Datum::Int4(0)],
            vec![Datum::Text("b".into()), Datum::Int4(1)],
        ],
    )
    .unwrap();
    let source_schema = vec![column("grp", OID_TEXT)];
    let source = InMemoryTable::from_rows(
        source_schema.clone(),
        vec![vec![Datum::Text("a".into())], vec![Datum::Text("a".into())]],
    )
    .unwrap();
    let mut join_schema = duplicate_target_schema();
    join_schema.extend(source_schema.clone());
    let join = Plan::NestedLoopJoin(rusty_planner::plan::NestedLoopJoin {
        left: Box::new(scan(extra_oid(), 1, &duplicate_target_schema())),
        right: Box::new(scan(source_oid(), 2, &source_schema)),
        join_type: JoinType::Inner,
        condition: Some(op(
            OpKind::Eq,
            var(1, 1, "grp", OID_TEXT),
            var(2, 1, "grp", OID_TEXT),
            OID_BOOL,
        )),
        schema: join_schema,
        stats: stats(),
    });
    let mut executor = Executor::new();
    executor.add_in_memory_table(extra_oid(), table.clone());
    executor.register_provider(source_oid(), source);
    let rows = run(&executor, &delete_using_plan(join));
    assert_eq!(rows.len(), 2);
    assert_eq!(
        table.rows(),
        vec![vec![Datum::Text("b".into()), Datum::Int4(1)]]
    );
}

// ---------------------------------------------------------------------------
// RecursiveUnion UNION ALL
// ---------------------------------------------------------------------------

fn recursive_union_plan(union_all: bool, seed: &[Option<i32>]) -> Plan {
    let schema = vec![column("n", OID_INT4)];
    let seed_rows = seed
        .iter()
        .map(|value| {
            vec![match value {
                Some(value) => int4_const(*value),
                None => null_const(OID_INT4),
            }]
        })
        .collect();
    let working = Plan::WorkTableScan(rusty_planner::plan::WorkTableScanPlan {
        cte_index: 0,
        name: "r".into(),
        schema: schema.clone(),
        stats: stats(),
    });
    let recursive = Plan::Project(rusty_planner::plan::Project {
        input: Box::new(Plan::Filter(Filter {
            input: Box::new(working),
            predicate: op(
                OpKind::Lt,
                var(1, 1, "n", OID_INT4),
                int4_const(3),
                OID_BOOL,
            ),
            schema: schema.clone(),
            stats: stats(),
        })),
        target_list: vec![target(
            1,
            "n",
            op(
                OpKind::Add,
                var(1, 1, "n", OID_INT4),
                int4_const(1),
                OID_INT4,
            ),
        )],
        schema: schema.clone(),
        stats: stats(),
    });
    Plan::RecursiveUnion(rusty_planner::plan::RecursiveUnionPlan {
        seed: Box::new(values(seed_rows, schema.clone())),
        working_table: Box::new(scan(extra_oid(), 1, &schema)),
        recursive_term: Box::new(recursive),
        all: union_all,
        max_depth: 10,
        schema,
        stats: stats(),
    })
}

#[test]
fn recursive_union_all_keeps_duplicates_in_planner_node() {
    let executor = Executor::new();
    let rows = run(
        &executor,
        &recursive_union_plan(true, &[Some(1), Some(1), Some(2)]),
    );
    assert_eq!(
        rows,
        vec![
            vec![Datum::Int4(1)],
            vec![Datum::Int4(1)],
            vec![Datum::Int4(2)],
            vec![Datum::Int4(2)],
            vec![Datum::Int4(2)],
            vec![Datum::Int4(3)],
            vec![Datum::Int4(3)],
            vec![Datum::Int4(3)],
        ]
    );
}

#[test]
fn recursive_union_deduplicates_in_planner_node() {
    let executor = Executor::new();
    let rows = run(
        &executor,
        &recursive_union_plan(false, &[Some(1), Some(1), Some(2)]),
    );
    assert_eq!(
        rows,
        vec![
            vec![Datum::Int4(1)],
            vec![Datum::Int4(2)],
            vec![Datum::Int4(3)],
        ]
    );
}

// ---------------------------------------------------------------------------
// Ordered-set aggregates
// ---------------------------------------------------------------------------

fn aggregate_call(
    name: &str,
    args: Vec<Expr>,
    order_by: Vec<SortGroupClause>,
    result_type: u32,
) -> Expr {
    Expr::Aggregate(AggregateExpr {
        name: name.to_owned(),
        args,
        distinct: false,
        filter: None,
        order_by,
        star: false,
        within_group: Vec::new(),
        result_type,
    })
}

fn ordered_aggregate_plan(input_rows: Vec<Vec<Expr>>, aggregate: Expr, result_type: u32) -> Plan {
    let schema = vec![column("x", OID_INT4)];
    Plan::HashAggregate(HashAggregate {
        input: Box::new(values(input_rows, schema)),
        group_by: Vec::new(),
        aggregates: vec![aggregate],
        schema: vec![column("result", result_type)],
        stats: stats(),
    })
}

fn int_rows(values: &[i32]) -> Vec<Vec<Expr>> {
    values
        .iter()
        .map(|value| vec![int4_const(*value)])
        .collect()
}

#[test]
fn percentile_disc_honors_within_group_desc() {
    let executor = Executor::new();
    let ascending = ordered_aggregate_plan(
        int_rows(&[3, 1, 4, 2]),
        aggregate_call(
            "percentile_disc",
            vec![float8_const("0.5")],
            vec![SortGroupClause {
                expr: var(1, 1, "x", OID_INT4),
                ascending: true,
                nulls_first: false,
            }],
            OID_INT4,
        ),
        OID_INT4,
    );
    assert_eq!(run(&executor, &ascending), vec![vec![Datum::Int4(2)]]);
    let descending = ordered_aggregate_plan(
        int_rows(&[3, 1, 4, 2]),
        aggregate_call(
            "percentile_disc",
            vec![float8_const("0.5")],
            vec![SortGroupClause {
                expr: var(1, 1, "x", OID_INT4),
                ascending: false,
                nulls_first: true,
            }],
            OID_INT4,
        ),
        OID_INT4,
    );
    assert_eq!(run(&executor, &descending), vec![vec![Datum::Int4(3)]]);
}

#[test]
fn mode_honors_within_group_order_for_ties() {
    let executor = Executor::new();
    let ascending = ordered_aggregate_plan(
        int_rows(&[2, 1, 2, 1]),
        aggregate_call(
            "mode",
            Vec::new(),
            vec![SortGroupClause {
                expr: var(1, 1, "x", OID_INT4),
                ascending: true,
                nulls_first: false,
            }],
            OID_INT4,
        ),
        OID_INT4,
    );
    assert_eq!(run(&executor, &ascending), vec![vec![Datum::Int4(1)]]);
    let descending = ordered_aggregate_plan(
        int_rows(&[1, 2, 1, 2]),
        aggregate_call(
            "mode",
            Vec::new(),
            vec![SortGroupClause {
                expr: var(1, 1, "x", OID_INT4),
                ascending: false,
                nulls_first: true,
            }],
            OID_INT4,
        ),
        OID_INT4,
    );
    assert_eq!(run(&executor, &descending), vec![vec![Datum::Int4(2)]]);
}

#[test]
fn ordered_aggregate_respects_nulls_first_and_last() {
    let executor = Executor::new();
    let rows = vec![
        vec![int4_const(2)],
        vec![null_const(OID_INT4)],
        vec![int4_const(1)],
    ];
    let first = ordered_aggregate_plan(
        rows.clone(),
        aggregate_call(
            "array_agg",
            vec![var(1, 1, "x", OID_INT4)],
            vec![SortGroupClause {
                expr: var(1, 1, "x", OID_INT4),
                ascending: true,
                nulls_first: true,
            }],
            0,
        ),
        OID_INT4_ARRAY,
    );
    assert_eq!(
        run(&executor, &first),
        vec![vec![Datum::Array(vec![
            Datum::Null,
            Datum::Int4(1),
            Datum::Int4(2)
        ])]]
    );
    let last = ordered_aggregate_plan(
        rows,
        aggregate_call(
            "array_agg",
            vec![var(1, 1, "x", OID_INT4)],
            vec![SortGroupClause {
                expr: var(1, 1, "x", OID_INT4),
                ascending: true,
                nulls_first: false,
            }],
            0,
        ),
        OID_INT4_ARRAY,
    );
    assert_eq!(
        run(&executor, &last),
        vec![vec![Datum::Array(vec![
            Datum::Int4(1),
            Datum::Int4(2),
            Datum::Null
        ])]]
    );
}

#[test]
fn ordered_aggregates_are_batch_size_invariant() {
    for (batch_size, workers) in [(1, 0), (1024, 0), (1, 4), (1024, 4)] {
        let mut executor = Executor::with_config(
            ExecConfig::with_batch_size(batch_size).with_parallel_workers(workers),
        );
        executor.add_in_memory_table(target_oid(), main_table());
        let plan = ordered_aggregate_plan(
            int_rows(&[3, 1, 4, 2]),
            aggregate_call(
                "percentile_cont",
                vec![float8_const("0.5")],
                vec![SortGroupClause {
                    expr: var(1, 1, "x", OID_INT4),
                    ascending: true,
                    nulls_first: false,
                }],
                OID_FLOAT8,
            ),
            OID_FLOAT8,
        );
        assert_eq!(
            run(&executor, &plan),
            vec![vec![Datum::Float8(2.5)]],
            "batch {batch_size}, workers {workers}"
        );
    }
}

// ---------------------------------------------------------------------------
// Expression edge cases
// ---------------------------------------------------------------------------

fn eval_expr(expr: Expr, type_oid: u32) -> Result<Datum, ExecError> {
    let executor = Executor::new();
    let plan = Plan::Result(ResultPlan {
        one_row: true,
        filter: None,
        target_list: vec![target(1, "result", expr)],
        schema: vec![column("result", type_oid)],
        stats: stats(),
    });
    let rows = executor.execute(&plan)?;
    Ok(rows
        .first()
        .and_then(|batch| batch.row(0))
        .and_then(|row| row.into_iter().next())
        .unwrap_or(Datum::Null))
}

#[test]
fn integer_overflow_messages_match_postgres() {
    let smallint = eval_expr(
        op(
            OpKind::Add,
            int4_typed_const(32767, OID_INT2),
            int4_typed_const(1, OID_INT2),
            OID_INT2,
        ),
        OID_INT2,
    )
    .unwrap_err();
    assert_eq!(smallint.sqlstate(), "22003");
    assert_eq!(smallint.to_string(), "smallint out of range");
    let integer = eval_expr(
        op(
            OpKind::Add,
            int4_typed_const(i32::MAX, OID_INT4),
            int4_const(1),
            OID_INT4,
        ),
        OID_INT4,
    )
    .unwrap_err();
    assert_eq!(integer.sqlstate(), "22003");
    assert_eq!(integer.to_string(), "integer out of range");
    let bigint = eval_expr(
        op(
            OpKind::Add,
            Expr::Const(Const {
                value: ConstValue::Number(i64::MAX.to_string()),
                const_type: OID_INT8,
            }),
            Expr::Const(Const {
                value: ConstValue::Number("1".into()),
                const_type: OID_INT8,
            }),
            OID_INT8,
        ),
        OID_INT8,
    )
    .unwrap_err();
    assert_eq!(bigint.sqlstate(), "22003");
    assert_eq!(bigint.to_string(), "bigint out of range");
}

#[test]
fn division_and_modulo_by_zero_match_postgres() {
    for (kind, type_oid) in [
        (OpKind::Div, OID_INT4),
        (OpKind::Mod, OID_INT4),
        (OpKind::Div, OID_INT2),
        (OpKind::Mod, OID_INT8),
        (OpKind::Div, OID_FLOAT8),
        (OpKind::Div, OID_NUMERIC),
    ] {
        let left = match type_oid {
            OID_INT2 => int4_typed_const(1, OID_INT2),
            OID_INT4 => int4_const(1),
            OID_INT8 => Expr::Const(Const {
                value: ConstValue::Number("1".into()),
                const_type: OID_INT8,
            }),
            OID_FLOAT8 => float8_const("1"),
            _ => Expr::Const(Const {
                value: ConstValue::Number("1".into()),
                const_type: OID_NUMERIC,
            }),
        };
        let right = match type_oid {
            OID_INT2 => int4_typed_const(0, OID_INT2),
            OID_INT4 => int4_const(0),
            OID_INT8 => Expr::Const(Const {
                value: ConstValue::Number("0".into()),
                const_type: OID_INT8,
            }),
            OID_FLOAT8 => float8_const("0"),
            _ => Expr::Const(Const {
                value: ConstValue::Number("0".into()),
                const_type: OID_NUMERIC,
            }),
        };
        let error = eval_expr(op(kind, left, right, type_oid), type_oid).unwrap_err();
        assert_eq!(error.sqlstate(), "22012", "{kind:?} {type_oid}");
        assert_eq!(error.to_string(), "division by zero");
    }
}

#[test]
fn like_ilike_escape_and_similar_to() {
    let like_escape = Expr::Like {
        expr: Box::new(text_const("a%b")),
        pattern: Box::new(text_const("a!%b")),
        escape: Some(Box::new(text_const("!"))),
        case_insensitive: false,
        similar: false,
        negated: false,
    };
    assert_eq!(eval_expr(like_escape, OID_BOOL).unwrap(), Datum::Bool(true));
    let mismatched = Expr::Like {
        expr: Box::new(text_const("abc")),
        pattern: Box::new(text_const("a!%b")),
        escape: Some(Box::new(text_const("!"))),
        case_insensitive: false,
        similar: false,
        negated: false,
    };
    assert_eq!(eval_expr(mismatched, OID_BOOL).unwrap(), Datum::Bool(false));
    let ilike_escape = Expr::Like {
        expr: Box::new(text_const("A%B")),
        pattern: Box::new(text_const("a!%b")),
        escape: Some(Box::new(text_const("!"))),
        case_insensitive: true,
        similar: false,
        negated: false,
    };
    assert_eq!(
        eval_expr(ilike_escape, OID_BOOL).unwrap(),
        Datum::Bool(true)
    );
    let empty_escape = Expr::Like {
        expr: Box::new(text_const("a%b")),
        pattern: Box::new(text_const("a%")),
        escape: Some(Box::new(text_const(""))),
        case_insensitive: false,
        similar: false,
        negated: false,
    };
    assert_eq!(
        eval_expr(empty_escape, OID_BOOL).unwrap(),
        Datum::Bool(true)
    );
    let trailing_escape = Expr::Like {
        expr: Box::new(text_const("abc")),
        pattern: Box::new(text_const("a!")),
        escape: Some(Box::new(text_const("!"))),
        case_insensitive: false,
        similar: false,
        negated: false,
    };
    let error = eval_expr(trailing_escape, OID_BOOL).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("LIKE pattern must not end with escape character")
    );
    let similar = Expr::Like {
        expr: Box::new(text_const("abc")),
        pattern: Box::new(text_const("a%")),
        escape: None,
        case_insensitive: false,
        similar: true,
        negated: false,
    };
    assert_eq!(eval_expr(similar, OID_BOOL).unwrap(), Datum::Bool(true));
    let not_similar = Expr::Like {
        expr: Box::new(text_const("abc")),
        pattern: Box::new(text_const("a_c")),
        escape: None,
        case_insensitive: false,
        similar: true,
        negated: true,
    };
    assert_eq!(
        eval_expr(not_similar, OID_BOOL).unwrap(),
        Datum::Bool(false)
    );
}

#[test]
fn array_subscripts_and_slices() {
    let array = Expr::Array {
        elements: vec![int4_const(1), int4_const(2), int4_const(3)],
        element_type: OID_INT4,
    };
    let subscript = |lower: Option<Expr>, upper: Option<Expr>, is_slice: bool| Expr::Subscript {
        expr: Box::new(array.clone()),
        lower: lower.map(Box::new),
        upper: upper.map(Box::new),
        is_slice,
        result_type: OID_INT4,
    };
    assert_eq!(
        eval_expr(subscript(Some(int4_const(2)), None, false), OID_INT4).unwrap(),
        Datum::Int4(2)
    );
    assert_eq!(
        eval_expr(subscript(Some(int4_const(0)), None, false), OID_INT4).unwrap(),
        Datum::Null
    );
    assert_eq!(
        eval_expr(subscript(Some(int4_const(4)), None, false), OID_INT4).unwrap(),
        Datum::Null
    );
    assert_eq!(
        eval_expr(
            subscript(Some(int4_const(1)), Some(int4_const(2)), true),
            OID_INT4
        )
        .unwrap(),
        Datum::Array(vec![Datum::Int4(1), Datum::Int4(2)])
    );
    assert_eq!(
        eval_expr(subscript(Some(int4_const(2)), None, true), OID_INT4).unwrap(),
        Datum::Array(vec![Datum::Int4(2), Datum::Int4(3)])
    );
    assert_eq!(
        eval_expr(subscript(None, Some(int4_const(2)), true), OID_INT4).unwrap(),
        Datum::Array(vec![Datum::Int4(1), Datum::Int4(2)])
    );
    assert_eq!(
        eval_expr(
            subscript(Some(int4_const(3)), Some(int4_const(1)), true),
            OID_INT4
        )
        .unwrap(),
        Datum::Array(Vec::new())
    );
    assert_eq!(
        eval_expr(subscript(Some(null_const(OID_INT4)), None, false), OID_INT4).unwrap(),
        Datum::Null
    );
}

#[test]
fn array_column_subscript_reads_stored_array() {
    let schema = vec![column("items", OID_INT4_ARRAY)];
    let mut executor = Executor::new();
    executor.add_in_memory_table(
        target_oid(),
        InMemoryTable::from_rows(
            schema.clone(),
            vec![vec![Datum::Array(vec![Datum::Int4(10), Datum::Int4(20)])]],
        )
        .unwrap(),
    );
    let plan = Plan::Project(rusty_planner::plan::Project {
        input: Box::new(scan(target_oid(), 1, &schema)),
        target_list: vec![target(
            1,
            "second",
            Expr::Subscript {
                expr: Box::new(var(1, 1, "items", OID_INT4_ARRAY)),
                lower: Some(Box::new(int4_const(2))),
                upper: None,
                is_slice: false,
                result_type: OID_INT4,
            },
        )],
        schema: vec![column("second", OID_INT4)],
        stats: stats(),
    });
    assert_eq!(run(&executor, &plan), vec![vec![Datum::Int4(20)]]);
}

#[test]
fn row_comparisons_follow_postgres_null_semantics() {
    let row = |items: Vec<Expr>| Expr::Row(items);
    let equal = op(
        OpKind::Eq,
        row(vec![int4_const(1), int4_const(2)]),
        row(vec![int4_const(1), int4_const(2)]),
        OID_BOOL,
    );
    assert_eq!(eval_expr(equal, OID_BOOL).unwrap(), Datum::Bool(true));
    let less = op(
        OpKind::Lt,
        row(vec![int4_const(1), int4_const(2)]),
        row(vec![int4_const(1), int4_const(3)]),
        OID_BOOL,
    );
    assert_eq!(eval_expr(less, OID_BOOL).unwrap(), Datum::Bool(true));
    let greater = op(
        OpKind::Gt,
        row(vec![int4_const(2), int4_const(0)]),
        row(vec![int4_const(1), int4_const(9)]),
        OID_BOOL,
    );
    assert_eq!(eval_expr(greater, OID_BOOL).unwrap(), Datum::Bool(true));
    let not_equal = op(
        OpKind::NotEq,
        row(vec![int4_const(1), int4_const(2)]),
        row(vec![int4_const(1), int4_const(2)]),
        OID_BOOL,
    );
    assert_eq!(eval_expr(not_equal, OID_BOOL).unwrap(), Datum::Bool(false));
    let null_equal = op(
        OpKind::Eq,
        row(vec![int4_const(1), null_const(OID_INT4)]),
        row(vec![int4_const(1), null_const(OID_INT4)]),
        OID_BOOL,
    );
    assert_eq!(eval_expr(null_equal, OID_BOOL).unwrap(), Datum::Null);
    let null_less = op(
        OpKind::Lt,
        row(vec![int4_const(1), null_const(OID_INT4)]),
        row(vec![int4_const(1), int4_const(2)]),
        OID_BOOL,
    );
    assert_eq!(eval_expr(null_less, OID_BOOL).unwrap(), Datum::Null);
    let row_is_null = Expr::IsNull {
        expr: Box::new(row(vec![null_const(OID_INT4), null_const(OID_INT4)])),
        negated: false,
    };
    assert_eq!(eval_expr(row_is_null, OID_BOOL).unwrap(), Datum::Bool(true));
    let row_not_all_null = Expr::IsNull {
        expr: Box::new(row(vec![int4_const(1), null_const(OID_INT4)])),
        negated: false,
    };
    assert_eq!(
        eval_expr(row_not_all_null, OID_BOOL).unwrap(),
        Datum::Bool(false)
    );
}

#[test]
fn distinct_and_null_ordering_defaults() {
    let table = InMemoryTable::from_rows(
        vec![column("v", OID_INT4)],
        vec![
            vec![Datum::Int4(2)],
            vec![Datum::Null],
            vec![Datum::Int4(1)],
            vec![Datum::Null],
            vec![Datum::Int4(2)],
        ],
    )
    .unwrap();
    let mut executor = Executor::new();
    executor.add_in_memory_table(target_oid(), table);
    let sort_plan = |ascending: bool| {
        Plan::Sort(rusty_planner::plan::Sort {
            input: Box::new(scan(target_oid(), 1, &[column("v", OID_INT4)])),
            sort_keys: vec![SortGroupClause {
                expr: var(1, 1, "v", OID_INT4),
                ascending,
                nulls_first: !ascending,
            }],
            schema: vec![column("v", OID_INT4)],
            stats: stats(),
        })
    };
    assert_eq!(
        run(&executor, &sort_plan(true)),
        vec![
            vec![Datum::Int4(1)],
            vec![Datum::Int4(2)],
            vec![Datum::Int4(2)],
            vec![Datum::Null],
            vec![Datum::Null],
        ]
    );
    assert_eq!(
        run(&executor, &sort_plan(false)),
        vec![
            vec![Datum::Null],
            vec![Datum::Null],
            vec![Datum::Int4(2)],
            vec![Datum::Int4(2)],
            vec![Datum::Int4(1)],
        ]
    );
    let distinct = Plan::HashAggregate(HashAggregate {
        input: Box::new(scan(target_oid(), 1, &[column("v", OID_INT4)])),
        group_by: vec![var(1, 1, "v", OID_INT4)],
        aggregates: Vec::new(),
        schema: vec![column("v", OID_INT4)],
        stats: stats(),
    });
    assert_eq!(
        run(&executor, &distinct),
        vec![
            vec![Datum::Int4(2)],
            vec![Datum::Null],
            vec![Datum::Int4(1)],
        ]
    );
}

fn setop_plan(
    op: SetOperationKind,
    all: bool,
    left: Vec<Vec<Expr>>,
    right: Vec<Vec<Expr>>,
) -> Plan {
    let schema = vec![column("v", OID_INT4)];
    Plan::SetOp(SetOpPlan {
        op,
        all,
        strategy: rusty_planner::plan::SetOpStrategy::Sorted,
        pathkeys: Vec::new(),
        left: Box::new(values(left, schema.clone())),
        right: Box::new(values(right, schema.clone())),
        schema,
        stats: stats(),
    })
}

#[test]
fn set_operation_all_keeps_duplicates_and_nulls() {
    let left = vec![
        vec![int4_const(1)],
        vec![int4_const(1)],
        vec![int4_const(2)],
        vec![null_const(OID_INT4)],
    ];
    let right = vec![vec![int4_const(1)], vec![null_const(OID_INT4)]];
    let executor = Executor::new();
    assert_eq!(
        run(
            &executor,
            &setop_plan(SetOperationKind::Union, true, left.clone(), right.clone())
        ),
        vec![
            vec![Datum::Int4(1)],
            vec![Datum::Int4(1)],
            vec![Datum::Int4(1)],
            vec![Datum::Int4(2)],
            vec![Datum::Null],
            vec![Datum::Null],
        ]
    );
    assert_eq!(
        run(
            &executor,
            &setop_plan(SetOperationKind::Union, false, left.clone(), right.clone())
        ),
        vec![
            vec![Datum::Int4(1)],
            vec![Datum::Int4(2)],
            vec![Datum::Null],
        ]
    );
    let left = vec![
        vec![int4_const(1)],
        vec![int4_const(1)],
        vec![int4_const(1)],
        vec![int4_const(2)],
    ];
    let right = vec![vec![int4_const(1)], vec![int4_const(1)]];
    assert_eq!(
        run(
            &executor,
            &setop_plan(
                SetOperationKind::Intersect,
                true,
                left.clone(),
                right.clone()
            )
        ),
        vec![vec![Datum::Int4(1)], vec![Datum::Int4(1)]]
    );
    assert_eq!(
        run(
            &executor,
            &setop_plan(SetOperationKind::Except, true, left, right)
        ),
        vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]
    );
}

#[test]
fn expressions_are_batch_size_invariant() {
    for batch_size in [1, 1024] {
        let mut executor = Executor::with_config(ExecConfig::with_batch_size(batch_size));
        executor.add_in_memory_table(target_oid(), main_table());
        let plan = Plan::Project(rusty_planner::plan::Project {
            input: Box::new(scan(target_oid(), 1, &main_schema())),
            target_list: vec![
                target(1, "id", var(1, 1, "id", OID_INT4)),
                target(
                    2,
                    "like",
                    Expr::Like {
                        expr: Box::new(var(1, 2, "grp", OID_TEXT)),
                        pattern: Box::new(text_const("a%")),
                        escape: Some(Box::new(text_const("!"))),
                        case_insensitive: false,
                        similar: false,
                        negated: false,
                    },
                ),
            ],
            schema: vec![column("id", OID_INT4), column("like", OID_BOOL)],
            stats: stats(),
        });
        let rows = run(&executor, &plan);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0][1], Datum::Bool(true));
        assert_eq!(rows[1][1], Datum::Bool(false));
        assert_eq!(rows[3][1], Datum::Null);
    }
}

#[test]
fn parallel_scan_update_from_matches_serial() {
    let mut serial = Executor::new();
    serial.add_in_memory_table(target_oid(), main_table());
    serial.register_provider(source_oid(), source_table());
    let mut parallel = Executor::with_config(ExecConfig::default().with_parallel_workers(4));
    parallel.add_in_memory_table(target_oid(), main_table());
    parallel.register_provider(source_oid(), source_table());
    let plan = update_from_plan(nested_loop_update_input());
    assert_eq!(run(&serial, &plan), run(&parallel, &plan));
}
