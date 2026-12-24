//! MERGE and recursive CTE tests.

use rusty_catalog::Oid;
use rusty_exec::{
    Batch, ExecError, Executor, InMemoryTable, MergeAction, MergePlan, MergeWhen, RecursiveCte,
};
use rusty_planner::cost::Cost;
use rusty_planner::plan::{
    CteScanPlan, Filter, MergePlan as PlannerMergePlan, NestedLoopJoin, NodeStats, Plan,
    PlanColumn, Project, RecursiveUnionPlan, SeqScan, WorkTableScanPlan,
};
use rusty_planner::query::{
    Assignment, Const, ConstValue, Expr, JoinType, MergeActionPlan, MergeWhenPlan, OpKind,
    ResolvedColumn, TargetEntry, Var,
};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT4, OID_TEXT};

fn target_oid() -> Oid {
    Oid::new(16_384)
}

fn source_oid() -> Oid {
    Oid::new(16_385)
}

fn working_oid() -> Oid {
    Oid::new(30_000)
}

fn edge_oid() -> Oid {
    Oid::new(30_001)
}

fn stats() -> NodeStats {
    NodeStats::new(Cost::new(0.0, 1.0), 1.0, 8)
}

fn column(name: &str, type_oid: u32) -> PlanColumn {
    PlanColumn::new(name, type_oid)
}

fn table_schema() -> Vec<PlanColumn> {
    vec![column("id", OID_INT4), column("val", OID_INT4)]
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
    Plan::Values(rusty_planner::plan::ValuesPlan {
        rows,
        schema,
        stats: stats(),
    })
}

fn int4_const(value: i32) -> Expr {
    Expr::Const(Const {
        value: ConstValue::Number(value.to_string()),
        const_type: OID_INT4,
    })
}

fn int_values(values: &[Option<i32>], name: &str) -> Plan {
    Plan::Values(rusty_planner::plan::ValuesPlan {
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

fn op(kind: OpKind, left: Expr, right: Expr, result_type: u32) -> Expr {
    Expr::Op {
        op: kind,
        left: Box::new(left),
        right: Box::new(right),
        result_type,
    }
}

// ---------------------------------------------------------------------------
// MERGE
// ---------------------------------------------------------------------------

fn merge_executor(target: InMemoryTable, source: InMemoryTable) -> Executor {
    let mut executor = Executor::new();
    executor.add_in_memory_table(target_oid(), target);
    executor.register_provider(source_oid(), source);
    executor
}

fn target_table() -> InMemoryTable {
    InMemoryTable::from_rows(
        table_schema(),
        vec![
            vec![Datum::Int4(1), Datum::Int4(10)],
            vec![Datum::Int4(2), Datum::Int4(20)],
            vec![Datum::Int4(3), Datum::Int4(30)],
        ],
    )
    .unwrap()
}

fn source_table(rows: Vec<Vec<Datum>>) -> InMemoryTable {
    InMemoryTable::from_rows(table_schema(), rows).unwrap()
}

fn assignment(attnum: i16, name: &str, value: Expr) -> Assignment {
    Assignment {
        column: ResolvedColumn {
            name: name.into(),
            attnum,
            type_oid: OID_INT4,
            not_null: false,
            hidden_from_star: false,
        },
        value,
    }
}

fn merge_plan(whens: Vec<MergeWhen>, returning: Vec<TargetEntry>) -> MergePlan {
    MergePlan {
        target: scan(target_oid(), 1, &table_schema()),
        relation_oid: target_oid(),
        source: scan(source_oid(), 2, &table_schema()),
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

fn returning_all() -> Vec<TargetEntry> {
    vec![
        TargetEntry {
            resno: 1,
            name: "id".into(),
            expr: var(1, 1, "id", OID_INT4),
        },
        TargetEntry {
            resno: 2,
            name: "val".into(),
            expr: var(1, 2, "val", OID_INT4),
        },
    ]
}

fn merge_rows(batches: Vec<Batch>) -> Vec<Vec<Datum>> {
    batches.iter().flat_map(Batch::rows).collect()
}

#[test]
fn merge_updates_matched_rows() {
    let executor = merge_executor(
        target_table(),
        source_table(vec![
            vec![Datum::Int4(1), Datum::Int4(100)],
            vec![Datum::Int4(2), Datum::Int4(200)],
        ]),
    );
    let plan = merge_plan(
        vec![MergeWhen {
            matched: true,
            condition: None,
            action: MergeAction::Update(vec![assignment(2, "val", var(2, 2, "val", OID_INT4))]),
        }],
        returning_all(),
    );
    let rows = merge_rows(executor.execute_merge(&plan).unwrap());
    assert_eq!(
        rows,
        vec![
            vec![Datum::Int4(1), Datum::Int4(100)],
            vec![Datum::Int4(2), Datum::Int4(200)],
        ]
    );
}

#[test]
fn merge_deletes_matched_rows() {
    let executor = merge_executor(
        target_table(),
        source_table(vec![vec![Datum::Int4(2), Datum::Int4(0)]]),
    );
    let plan = merge_plan(
        vec![MergeWhen {
            matched: true,
            condition: None,
            action: MergeAction::Delete,
        }],
        returning_all(),
    );
    let rows = merge_rows(executor.execute_merge(&plan).unwrap());
    assert_eq!(rows, vec![vec![Datum::Int4(2), Datum::Int4(20)]]);
}

#[test]
fn merge_inserts_unmatched_rows() {
    let executor = merge_executor(
        target_table(),
        source_table(vec![vec![Datum::Int4(4), Datum::Int4(400)]]),
    );
    let plan = merge_plan(
        vec![MergeWhen {
            matched: false,
            condition: None,
            action: MergeAction::Insert(vec![
                TargetEntry {
                    resno: 1,
                    name: "id".into(),
                    expr: var(2, 1, "id", OID_INT4),
                },
                TargetEntry {
                    resno: 2,
                    name: "val".into(),
                    expr: var(2, 2, "val", OID_INT4),
                },
            ]),
        }],
        returning_all(),
    );
    let rows = merge_rows(executor.execute_merge(&plan).unwrap());
    assert_eq!(rows, vec![vec![Datum::Int4(4), Datum::Int4(400)]]);
}

#[test]
fn merge_do_nothing_returns_nothing() {
    let executor = merge_executor(
        target_table(),
        source_table(vec![vec![Datum::Int4(1), Datum::Int4(0)]]),
    );
    let plan = merge_plan(
        vec![MergeWhen {
            matched: true,
            condition: None,
            action: MergeAction::DoNothing,
        }],
        returning_all(),
    );
    assert!(executor.execute_merge(&plan).unwrap().is_empty());
}

#[test]
fn merge_takes_the_first_matching_when() {
    let executor = merge_executor(
        target_table(),
        source_table(vec![vec![Datum::Int4(1), Datum::Int4(100)]]),
    );
    let plan = merge_plan(
        vec![
            MergeWhen {
                matched: true,
                condition: Some(op(
                    OpKind::Gt,
                    var(2, 2, "val", OID_INT4),
                    int4_const(50),
                    OID_BOOL,
                )),
                action: MergeAction::Update(vec![assignment(2, "val", var(2, 2, "val", OID_INT4))]),
            },
            MergeWhen {
                matched: true,
                condition: None,
                action: MergeAction::Delete,
            },
        ],
        returning_all(),
    );
    let rows = merge_rows(executor.execute_merge(&plan).unwrap());
    assert_eq!(rows, vec![vec![Datum::Int4(1), Datum::Int4(100)]]);
}

#[test]
fn merge_conditions_fall_through_in_order() {
    let executor = merge_executor(
        target_table(),
        source_table(vec![vec![Datum::Int4(1), Datum::Int4(100)]]),
    );
    let plan = merge_plan(
        vec![
            MergeWhen {
                matched: true,
                condition: Some(op(
                    OpKind::Eq,
                    var(1, 1, "id", OID_INT4),
                    int4_const(99),
                    OID_BOOL,
                )),
                action: MergeAction::Update(vec![assignment(2, "val", int4_const(-1))]),
            },
            MergeWhen {
                matched: true,
                condition: None,
                action: MergeAction::Delete,
            },
        ],
        returning_all(),
    );
    let rows = merge_rows(executor.execute_merge(&plan).unwrap());
    assert_eq!(rows, vec![vec![Datum::Int4(1), Datum::Int4(10)]]);
}

#[test]
fn merge_duplicate_sources_cannot_affect_a_row_twice() {
    let executor = merge_executor(
        target_table(),
        source_table(vec![
            vec![Datum::Int4(1), Datum::Int4(100)],
            vec![Datum::Int4(1), Datum::Int4(111)],
        ]),
    );
    let plan = merge_plan(
        vec![MergeWhen {
            matched: true,
            condition: None,
            action: MergeAction::Update(vec![assignment(2, "val", var(2, 2, "val", OID_INT4))]),
        }],
        returning_all(),
    );
    let error = executor.execute_merge(&plan).unwrap_err();
    assert_eq!(error.sqlstate(), "21000");
    assert!(
        error
            .to_string()
            .contains("MERGE command cannot affect row a second time")
    );
}

#[test]
fn merge_duplicate_sources_insert_each_row() {
    let executor = merge_executor(
        target_table(),
        source_table(vec![
            vec![Datum::Int4(4), Datum::Int4(400)],
            vec![Datum::Int4(4), Datum::Int4(444)],
        ]),
    );
    let plan = merge_plan(
        vec![MergeWhen {
            matched: false,
            condition: None,
            action: MergeAction::Insert(vec![
                TargetEntry {
                    resno: 1,
                    name: "id".into(),
                    expr: var(2, 1, "id", OID_INT4),
                },
                TargetEntry {
                    resno: 2,
                    name: "val".into(),
                    expr: var(2, 2, "val", OID_INT4),
                },
            ]),
        }],
        returning_all(),
    );
    let rows = merge_rows(executor.execute_merge(&plan).unwrap());
    assert_eq!(rows.len(), 2);
}

// ---------------------------------------------------------------------------
// Recursive CTEs
// ---------------------------------------------------------------------------

fn numbers_cte(
    base: Vec<Option<i32>>,
    union_all: bool,
    max_depth: usize,
    max_rows: usize,
) -> RecursiveCte {
    let schema = vec![column("n", OID_INT4)];
    let base = Plan::Values(rusty_planner::plan::ValuesPlan {
        rows: base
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
        schema: schema.clone(),
        stats: stats(),
    });
    let filtered = Plan::Filter(Filter {
        input: Box::new(scan(working_oid(), 1, &schema)),
        predicate: op(
            OpKind::Lt,
            var(1, 1, "n", OID_INT4),
            int4_const(5),
            OID_BOOL,
        ),
        schema: schema.clone(),
        stats: stats(),
    });
    let recursive = Plan::Project(Project {
        input: Box::new(filtered),
        target_list: vec![TargetEntry {
            resno: 1,
            name: "n".into(),
            expr: op(
                OpKind::Add,
                var(1, 1, "n", OID_INT4),
                int4_const(1),
                OID_INT4,
            ),
        }],
        schema: schema.clone(),
        stats: stats(),
    });
    RecursiveCte::new(base, recursive, working_oid(), schema)
        .with_union_all(union_all)
        .with_limits(max_depth, max_rows)
}

fn cte_numbers(executor: &Executor, cte: &RecursiveCte) -> Vec<i32> {
    executor
        .execute_recursive_cte(cte)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .map(|row| match row[0] {
            Datum::Int4(value) => value,
            _ => -1,
        })
        .collect()
}

#[test]
fn recursive_union_all_walks_the_working_table() {
    let executor = Executor::new();
    let numbers = cte_numbers(&executor, &numbers_cte(vec![Some(1)], true, 100, 100));
    assert_eq!(numbers, vec![1, 2, 3, 4, 5]);
}

#[test]
fn recursive_union_deduplicates() {
    let executor = Executor::new();
    let numbers = cte_numbers(
        &executor,
        &numbers_cte(vec![Some(1), Some(1), Some(2)], false, 100, 100),
    );
    assert_eq!(numbers, vec![1, 2, 3, 4, 5]);
}

#[test]
fn recursive_union_all_keeps_duplicates() {
    let executor = Executor::new();
    let numbers = cte_numbers(
        &executor,
        &numbers_cte(vec![Some(1), Some(1), Some(2)], true, 100, 100),
    );
    assert!(numbers.len() > 5);
    assert!(numbers.contains(&5));
}

#[test]
fn recursive_cte_fibonacci() {
    let executor = Executor::new();
    let schema = vec![column("a", OID_INT4), column("b", OID_INT4)];
    let base = values(vec![vec![int4_const(1), int4_const(1)]], schema.clone());
    let recursive_input = Plan::Filter(Filter {
        input: Box::new(scan(working_oid(), 1, &schema)),
        predicate: op(
            OpKind::Lt,
            var(1, 1, "a", OID_INT4),
            int4_const(13),
            OID_BOOL,
        ),
        schema: schema.clone(),
        stats: stats(),
    });
    let recursive = Plan::Project(Project {
        input: Box::new(recursive_input),
        target_list: vec![
            TargetEntry {
                resno: 1,
                name: "a".into(),
                expr: var(1, 2, "b", OID_INT4),
            },
            TargetEntry {
                resno: 2,
                name: "b".into(),
                expr: op(
                    OpKind::Add,
                    var(1, 1, "a", OID_INT4),
                    var(1, 2, "b", OID_INT4),
                    OID_INT4,
                ),
            },
        ],
        schema: schema.clone(),
        stats: stats(),
    });
    let cte = RecursiveCte::new(base, recursive, working_oid(), schema)
        .with_union_all(true)
        .with_limits(100, 100);
    let rows = executor
        .execute_recursive_cte(&cte)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 7);
    assert_eq!(rows[0], vec![Datum::Int4(1), Datum::Int4(1)]);
    assert_eq!(rows[6], vec![Datum::Int4(13), Datum::Int4(21)]);
}

#[test]
fn recursive_path_enumeration() {
    let mut executor = Executor::new();
    executor.add_in_memory_table(
        edge_oid(),
        InMemoryTable::from_rows(
            vec![column("from", OID_INT4), column("to", OID_INT4)],
            vec![
                vec![Datum::Int4(1), Datum::Int4(2)],
                vec![Datum::Int4(2), Datum::Int4(3)],
                vec![Datum::Int4(3), Datum::Int4(4)],
                vec![Datum::Int4(1), Datum::Int4(3)],
            ],
        )
        .unwrap(),
    );
    let schema = vec![column("node", OID_INT4), column("path", OID_TEXT)];
    let base = values(vec![vec![int4_const(1), text_const("1")]], schema.clone());
    let working = scan(working_oid(), 1, &schema);
    let edges = scan(
        edge_oid(),
        2,
        &[column("from", OID_INT4), column("to", OID_INT4)],
    );
    let join_schema = vec![
        column("node", OID_INT4),
        column("path", OID_TEXT),
        column("from", OID_INT4),
        column("to", OID_INT4),
    ];
    let joined = Plan::NestedLoopJoin(NestedLoopJoin {
        left: Box::new(working),
        right: Box::new(edges),
        join_type: JoinType::Inner,
        condition: Some(op(
            OpKind::Eq,
            var(1, 1, "node", OID_INT4),
            var(2, 1, "from", OID_INT4),
            OID_BOOL,
        )),
        schema: join_schema.clone(),
        stats: stats(),
    });
    let filtered = Plan::Filter(Filter {
        input: Box::new(joined),
        predicate: op(
            OpKind::NotEq,
            var(2, 2, "to", OID_INT4),
            int4_const(1),
            OID_BOOL,
        ),
        schema: join_schema,
        stats: stats(),
    });
    let recursive = Plan::Project(Project {
        input: Box::new(filtered),
        target_list: vec![
            TargetEntry {
                resno: 1,
                name: "node".into(),
                expr: var(2, 2, "to", OID_INT4),
            },
            TargetEntry {
                resno: 2,
                name: "path".into(),
                expr: Expr::Func {
                    name: "concat".into(),
                    args: vec![
                        var(1, 2, "path", OID_TEXT),
                        text_const("->"),
                        var(2, 2, "to", OID_INT4),
                    ],
                    result_type: OID_TEXT,
                },
            },
        ],
        schema: schema.clone(),
        stats: stats(),
    });
    let cte = RecursiveCte::new(base, recursive, working_oid(), schema)
        .with_union_all(true)
        .with_limits(10, 100);
    let rows = executor
        .execute_recursive_cte(&cte)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 6);
    assert!(
        rows.iter()
            .any(|row| row[1] == Datum::Text("1->2->3->4".into()))
    );
}

#[test]
fn recursive_depth_guard() {
    let executor = Executor::new();
    let error = executor
        .execute_recursive_cte(&numbers_cte(vec![Some(1)], true, 2, 100))
        .unwrap_err();
    assert!(matches!(error, ExecError::Plan(message) if message.contains("depth")));
}

#[test]
fn recursive_row_guard() {
    let executor = Executor::new();
    let error = executor
        .execute_recursive_cte(&numbers_cte(vec![Some(1)], true, 100, 3))
        .unwrap_err();
    assert!(matches!(error, ExecError::Plan(message) if message.contains("row count")));
}

#[test]
fn recursive_terminates_when_the_working_table_is_empty() {
    let executor = Executor::new();
    let numbers = cte_numbers(&executor, &numbers_cte(vec![Some(3)], true, 100, 100));
    assert_eq!(numbers, vec![3, 4, 5]);
}

#[test]
fn recursive_cte_with_null_base_stops() {
    let executor = Executor::new();
    let cte = numbers_cte(vec![None], true, 100, 100);
    let rows = executor.execute_recursive_cte(&cte).unwrap();
    assert_eq!(rows.iter().map(Batch::len).sum::<usize>(), 1);
}

// ---------------------------------------------------------------------------
// Planner node shapes
// ---------------------------------------------------------------------------

#[test]
fn planner_cte_scan_materializes_its_body() {
    let executor = Executor::new();
    let plan = Plan::CteScan(CteScanPlan {
        cte_index: 1,
        name: "c".into(),
        subplan: Box::new(int_values(&[Some(1), Some(2)], "k")),
        schema: vec![column("k", OID_INT4)],
        stats: stats(),
    });
    let rows = executor
        .execute(&plan)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 2);
}

#[test]
fn planner_recursive_union_executes() {
    let executor = Executor::new();
    let schema = vec![column("n", OID_INT4)];
    let working = Plan::WorkTableScan(WorkTableScanPlan {
        cte_index: 0,
        name: "r".into(),
        schema: schema.clone(),
        stats: stats(),
    });
    let recursive = Plan::Project(Project {
        input: Box::new(Plan::Filter(Filter {
            input: Box::new(working.clone()),
            predicate: op(
                OpKind::Lt,
                var(1, 1, "n", OID_INT4),
                int4_const(3),
                OID_BOOL,
            ),
            schema: schema.clone(),
            stats: stats(),
        })),
        target_list: vec![TargetEntry {
            resno: 1,
            name: "n".into(),
            expr: op(
                OpKind::Add,
                var(1, 1, "n", OID_INT4),
                int4_const(1),
                OID_INT4,
            ),
        }],
        schema: schema.clone(),
        stats: stats(),
    });
    let plan = Plan::RecursiveUnion(RecursiveUnionPlan {
        seed: Box::new(int_values(&[Some(1)], "n")),
        working_table: Box::new(working),
        recursive_term: Box::new(recursive),
        all: false,
        max_depth: 10,
        schema,
        stats: stats(),
    });
    let rows = executor
        .execute(&plan)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .map(|row| row[0].clone())
        .collect::<Vec<_>>();
    assert_eq!(rows, vec![Datum::Int4(1), Datum::Int4(2), Datum::Int4(3)]);
}

#[test]
fn planner_merge_node_updates_and_returns() {
    let mut executor = Executor::new();
    executor.add_in_memory_table(
        target_oid(),
        InMemoryTable::from_rows(
            table_schema(),
            vec![
                vec![Datum::Int4(1), Datum::Int4(10)],
                vec![Datum::Int4(2), Datum::Int4(20)],
                vec![Datum::Int4(3), Datum::Int4(30)],
            ],
        )
        .unwrap(),
    );
    executor.register_provider(
        source_oid(),
        InMemoryTable::from_rows(
            table_schema(),
            vec![
                vec![Datum::Int4(1), Datum::Int4(100)],
                vec![Datum::Int4(2), Datum::Int4(200)],
            ],
        )
        .unwrap(),
    );
    let on = op(
        OpKind::Eq,
        var(1, 1, "id", OID_INT4),
        var(2, 1, "id", OID_INT4),
        OID_BOOL,
    );
    let mut join_schema = table_schema();
    join_schema.extend(table_schema());
    let input = Plan::NestedLoopJoin(NestedLoopJoin {
        left: Box::new(scan(target_oid(), 1, &table_schema())),
        right: Box::new(scan(source_oid(), 2, &table_schema())),
        join_type: JoinType::Left,
        condition: Some(on.clone()),
        schema: join_schema,
        stats: stats(),
    });
    let plan = Plan::Merge(PlannerMergePlan {
        relation_name: "t".into(),
        relation_oid: target_oid(),
        input: Box::new(input),
        on,
        whens: vec![MergeWhenPlan {
            matched: true,
            condition: None,
            action: MergeActionPlan::Update(vec![assignment(
                2,
                "val",
                op(
                    OpKind::Add,
                    var(2, 2, "val", OID_INT4),
                    int4_const(1),
                    OID_INT4,
                ),
            )]),
        }],
        returning: returning_all(),
        schema: vec![column("id", OID_INT4), column("val", OID_INT4)],
        stats: stats(),
    });
    let rows = executor
        .execute(&plan)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        vec![
            vec![Datum::Int4(1), Datum::Int4(101)],
            vec![Datum::Int4(2), Datum::Int4(201)],
        ]
    );
}
