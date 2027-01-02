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

#[test]
fn sql_projected_join_prunes_unused_columns_without_changing_results() {
    use rusty_catalog::{Attribute, BOOTSTRAP_SUPERUSER, Catalog, PUBLIC_NAMESPACE, RelKind};
    use rusty_planner::{CostModel, Planner, analyze_statement};

    let mut catalog = Catalog::bootstrap().unwrap();
    let mut tables = Vec::new();
    for (name, columns) in [
        (
            "left_data",
            vec![("id", OID_INT4), ("grp", OID_TEXT), ("payload", OID_TEXT)],
        ),
        (
            "right_data",
            vec![("fk", OID_INT4), ("value", OID_INT4), ("payload", OID_TEXT)],
        ),
    ] {
        let oid = catalog
            .create_relation(PUBLIC_NAMESPACE, name, RelKind::Table, BOOTSTRAP_SUPERUSER)
            .unwrap();
        for (index, (name, oid_type)) in columns.iter().enumerate() {
            catalog
                .add_attribute(
                    oid,
                    Attribute::new(*name, Oid::new(*oid_type), (index + 1) as i16).unwrap(),
                )
                .unwrap();
        }
        tables.push((oid, columns));
    }

    let payload = "x".repeat(4096);
    let left_rows = vec![
        vec![
            Datum::Int4(1),
            Datum::Text("keep".into()),
            Datum::Text(payload.clone()),
        ],
        vec![
            Datum::Int4(2),
            Datum::Text("skip".into()),
            Datum::Text(payload.clone()),
        ],
        vec![
            Datum::Int4(3),
            Datum::Text("keep".into()),
            Datum::Text(payload.clone()),
        ],
    ];
    let right_rows = vec![
        vec![
            Datum::Int4(1),
            Datum::Int4(10),
            Datum::Text(payload.clone()),
        ],
        vec![
            Datum::Int4(1),
            Datum::Int4(11),
            Datum::Text(payload.clone()),
        ],
        vec![
            Datum::Int4(2),
            Datum::Int4(20),
            Datum::Text(payload.clone()),
        ],
        vec![Datum::Int4(3), Datum::Int4(30), Datum::Text(payload)],
    ];
    let mut optimized = Executor::new();
    let mut baseline = Executor::with_config(ExecConfig::default().with_work_mem(1_000_000));
    for ((oid, columns), rows) in tables.iter().zip([left_rows, right_rows]) {
        let schema = columns
            .iter()
            .map(|(name, oid_type)| column(name, *oid_type))
            .collect();
        let table = InMemoryTable::from_rows(schema, rows).unwrap();
        optimized.add_in_memory_table(*oid, table.clone());
        baseline.add_in_memory_table(*oid, table);
    }
    let query = analyze_statement(
        &catalog,
        "SELECT a.id, b.value FROM left_data a JOIN right_data b ON a.id = b.fk \
         WHERE a.grp = 'keep' AND b.value > 10",
    )
    .unwrap();
    let mut model = CostModel::new();
    model.enable_mergejoin = false;
    model.enable_nestloop = false;
    let plan = Planner::with_cost_model(&catalog, model)
        .plan(&query)
        .unwrap();
    let (batches, metrics) = optimized.execute_analyzed(&plan).unwrap();
    let (baseline_batches, baseline_metrics) = baseline.execute_analyzed(&plan).unwrap();
    let rows: Vec<_> = batches.iter().flat_map(Batch::rows).collect();
    assert_eq!(
        rows,
        baseline_batches
            .iter()
            .flat_map(Batch::rows)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        rows,
        vec![
            vec![Datum::Int4(1), Datum::Int4(11)],
            vec![Datum::Int4(3), Datum::Int4(30)],
        ]
    );
    let join_memory = |metrics: &rusty_exec::AnalyzedPlan| {
        metrics
            .nodes
            .iter()
            .find(|node| node.node == "Hash Join")
            .unwrap()
            .memory_peak
    };
    eprintln!(
        "hash join accounted bytes: full={}, projected={}",
        join_memory(&baseline_metrics),
        join_memory(&metrics)
    );
    assert!(join_memory(&metrics) < join_memory(&baseline_metrics));

    let query = analyze_statement(
        &catalog,
        "SELECT count(*), sum(a.id) FROM left_data a JOIN right_data b ON a.id = b.fk \
         WHERE a.grp = 'keep' AND b.value > 10",
    )
    .unwrap();
    let plan = Planner::with_cost_model(&catalog, model)
        .plan(&query)
        .unwrap();
    let (batches, metrics) = optimized.execute_analyzed(&plan).unwrap();
    let (baseline_batches, baseline_metrics) = baseline.execute_analyzed(&plan).unwrap();
    assert_eq!(
        batches.iter().flat_map(Batch::rows).collect::<Vec<_>>(),
        vec![vec![Datum::Int8(2), Datum::Int8(4)]]
    );
    assert_eq!(
        batches.iter().flat_map(Batch::rows).collect::<Vec<_>>(),
        baseline_batches
            .iter()
            .flat_map(Batch::rows)
            .collect::<Vec<_>>()
    );
    assert!(join_memory(&metrics) < join_memory(&baseline_metrics));
}

#[test]
fn projected_scan_keeps_empty_rows_tids_and_conversion_errors() {
    let schema = vec![column("id", OID_INT4), column("unused", OID_INT4)];
    let rows = vec![
        vec![Datum::Int4(1), Datum::Int4(2)],
        vec![Datum::Int4(3), Datum::Int4(4)],
    ];
    let mut executor = Executor::with_config(ExecConfig::with_batch_size(1));
    executor.add_in_memory_table(
        main_oid(),
        InMemoryTable::from_rows(schema.clone(), rows).unwrap(),
    );
    let source = scan(main_oid(), 1, &schema);
    let source_tids: Vec<_> = executor
        .execute(&source)
        .unwrap()
        .iter()
        .flat_map(|batch| {
            (0..batch.len())
                .map(|index| batch.tid(index))
                .collect::<Vec<_>>()
        })
        .collect();
    let always_true = Expr::Const(Const {
        value: ConstValue::Boolean(true),
        const_type: OID_BOOL,
    });
    let plan = project(
        filter(source, always_true.clone(), &schema),
        vec![target(1, "constant", int4_const(7))],
        vec![column("constant", OID_INT4)],
    );
    let batches = executor.execute(&plan).unwrap();
    assert_eq!(
        batches.iter().flat_map(Batch::rows).collect::<Vec<_>>(),
        vec![vec![Datum::Int4(7)], vec![Datum::Int4(7)]]
    );
    let result_tids: Vec<_> = batches
        .iter()
        .flat_map(|batch| {
            (0..batch.len())
                .map(|index| batch.tid(index))
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(result_tids, source_tids);

    let table = InMemoryTable::from_rows(
        schema.clone(),
        vec![vec![Datum::Int4(1), Datum::Text("not an integer".into())]],
    )
    .unwrap();
    let mut bad = Executor::new();
    let mut baseline = Executor::with_config(ExecConfig::default().with_work_mem(1_000_000));
    bad.add_in_memory_table(main_oid(), table.clone());
    baseline.add_in_memory_table(main_oid(), table);
    let bad_plan = project(
        filter(scan(main_oid(), 1, &schema), always_true, &schema),
        vec![target(1, "id", var(1, 1, "id", OID_INT4))],
        vec![column("id", OID_INT4)],
    );
    let error = plan_error(&bad, &bad_plan);
    assert!(matches!(error, ExecError::Type(_)));
    assert_eq!(
        error.to_string(),
        plan_error(&baseline, &bad_plan).to_string()
    );
}

#[test]
fn projection_preserves_errors_from_unverified_provider_batches() {
    use rusty_exec::{TableCursor, TableProvider, Vector};

    #[derive(Default)]
    struct UnverifiedProvider;
    #[derive(Default)]
    struct SchemaMismatchProvider;
    struct UnverifiedCursor(Option<Batch>);

    impl TableProvider for UnverifiedProvider {
        fn schema(&self) -> Vec<PlanColumn> {
            vec![column("id", OID_INT4), column("unused", OID_INT4)]
        }

        fn scan(&self, _: usize) -> Result<Box<dyn TableCursor>, ExecError> {
            let batch = Batch::try_new(vec![
                Vector::Int4(vec![Some(1)]),
                Vector::Text(vec![Some("not an integer".into())]),
            ])?;
            Ok(Box::new(UnverifiedCursor(Some(batch))))
        }
    }

    impl TableProvider for SchemaMismatchProvider {
        fn schema(&self) -> Vec<PlanColumn> {
            vec![column("id", OID_INT4), column("unused", OID_TEXT)]
        }

        fn scan(&self, batch_size: usize) -> Result<Box<dyn TableCursor>, ExecError> {
            UnverifiedProvider.scan(batch_size)
        }

        fn guarantees_typed_batches(&self) -> bool {
            true
        }
    }

    impl TableCursor for UnverifiedCursor {
        fn next_batch(&mut self) -> Result<Option<Batch>, ExecError> {
            Ok(self.0.take())
        }
    }

    let left = vec![column("id", OID_INT4), column("unused", OID_INT4)];
    let right = vec![column("fk", OID_INT4)];
    let mut combined = left.clone();
    combined.extend(right.clone());
    let plan = project(
        hash_join(
            scan(main_oid(), 1, &left),
            scan(right_oid(), 2, &right),
            combined,
            JoinType::Inner,
            vec![(var(2, 1, "fk", OID_INT4), var(1, 1, "id", OID_INT4))],
            None,
        ),
        vec![target(1, "id", var(1, 1, "id", OID_INT4))],
        vec![column("id", OID_INT4)],
    );
    fn assert_same_error<P: TableProvider + Default + 'static>(plan: &Plan, right: &[PlanColumn]) {
        let right_table =
            InMemoryTable::from_rows(right.to_vec(), vec![vec![Datum::Int4(1)]]).unwrap();
        let mut optimized = Executor::new();
        let mut baseline = Executor::with_config(ExecConfig::default().with_work_mem(1_000_000));
        for executor in [&mut optimized, &mut baseline] {
            executor.register_provider(main_oid(), P::default());
            executor.add_in_memory_table(right_oid(), right_table.clone());
        }
        let error = plan_error(&optimized, plan);
        assert!(matches!(error, ExecError::Type(_)));
        assert_eq!(error.to_string(), plan_error(&baseline, plan).to_string());
    }
    assert_same_error::<UnverifiedProvider>(&plan, &right);
    assert_same_error::<SchemaMismatchProvider>(&plan, &right);
}

#[test]
fn projection_keeps_finite_hash_join_memory_limit() {
    let left = vec![column("id", OID_INT4), column("payload", OID_TEXT)];
    let right = vec![column("fk", OID_INT4)];
    let mut combined = left.clone();
    combined.extend(right.clone());
    let plan = project(
        hash_join(
            scan(main_oid(), 1, &left),
            scan(right_oid(), 2, &right),
            combined,
            JoinType::Inner,
            vec![(var(2, 1, "fk", OID_INT4), var(1, 1, "id", OID_INT4))],
            None,
        ),
        vec![target(1, "id", var(1, 1, "id", OID_INT4))],
        vec![column("id", OID_INT4)],
    );
    let left_table = InMemoryTable::from_rows(
        left,
        vec![vec![Datum::Int4(1), Datum::Text("x".repeat(4096))]],
    )
    .unwrap();
    let right_table = InMemoryTable::from_rows(right, vec![vec![Datum::Int4(1)]]).unwrap();
    let mut unlimited = Executor::new();
    let mut limited = Executor::with_config(ExecConfig::default().with_work_mem(256));
    for executor in [&mut unlimited, &mut limited] {
        executor.add_in_memory_table(main_oid(), left_table.clone());
        executor.add_in_memory_table(right_oid(), right_table.clone());
    }

    assert_eq!(run(&unlimited, &plan), vec![vec![Datum::Int4(1)]]);
    assert!(matches!(
        plan_error(&limited, &plan),
        ExecError::OutOfMemory {
            limit: Some(256),
            ..
        }
    ));
}

#[test]
fn projected_self_join_preserves_qualified_columns_and_tids() {
    let schema = vec![
        column("id", OID_INT4),
        column("value", OID_INT4),
        column("payload", OID_TEXT),
    ];
    let left_rows = [5, 11]
        .into_iter()
        .map(|value| {
            vec![
                Datum::Int4(1),
                Datum::Int4(value),
                Datum::Text("left".into()),
            ]
        })
        .collect();
    let right_rows = [10, 15]
        .into_iter()
        .map(|value| {
            vec![
                Datum::Int4(1),
                Datum::Int4(value),
                Datum::Text("right".into()),
            ]
        })
        .collect();
    let mut optimized = Executor::new();
    let mut baseline = Executor::with_config(ExecConfig::default().with_work_mem(1_000_000));
    for (oid, rows) in [(main_oid(), left_rows), (right_oid(), right_rows)] {
        let table = InMemoryTable::from_rows(schema.clone(), rows).unwrap();
        optimized.add_in_memory_table(oid, table.clone());
        baseline.add_in_memory_table(oid, table);
    }
    let mut combined = schema.clone();
    combined.extend(schema.clone());
    let join = hash_join(
        scan(right_oid(), 2, &schema),
        scan(main_oid(), 1, &schema),
        combined,
        JoinType::Inner,
        vec![(var(1, 1, "id", OID_INT4), var(2, 1, "id", OID_INT4))],
        Some(compare(
            OpKind::Lt,
            var(1, 2, "value", OID_INT4),
            var(2, 2, "value", OID_INT4),
        )),
    );
    let plan = project(
        join,
        vec![target(1, "value", var(1, 2, "value", OID_INT4))],
        vec![column("value", OID_INT4)],
    );
    let result = optimized.execute(&plan).unwrap();
    let expected = baseline.execute(&plan).unwrap();
    assert_eq!(
        result.iter().flat_map(Batch::rows).collect::<Vec<_>>(),
        vec![
            vec![Datum::Int4(5)],
            vec![Datum::Int4(5)],
            vec![Datum::Int4(11)]
        ]
    );
    assert_eq!(
        result.iter().flat_map(Batch::rows).collect::<Vec<_>>(),
        expected.iter().flat_map(Batch::rows).collect::<Vec<_>>()
    );
    let tids = |batches: &[Batch]| {
        batches
            .iter()
            .flat_map(|batch| {
                (0..batch.len())
                    .map(|index| batch.tid(index))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(tids(&result), tids(&expected));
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
fn hash_join_left_outer_preserves_unmatched_text_and_null_keys() {
    let mut executor = Executor::new();
    executor.add_in_memory_table(main_oid(), main_table());
    executor.add_in_memory_table(
        right_oid(),
        InMemoryTable::from_rows(
            right_schema(),
            vec![
                vec![Datum::Int4(11), Datum::Text("a".into())],
                vec![Datum::Int4(12), Datum::Text("a".into())],
                vec![Datum::Int4(13), Datum::Null],
            ],
        )
        .unwrap(),
    );
    let plan = hash_join(
        scan(right_oid(), 2, &right_schema()),
        scan(main_oid(), 1, &main_schema()),
        join_schema(),
        JoinType::Left,
        vec![(var(1, 2, "grp", OID_TEXT), var(2, 2, "label", OID_TEXT))],
        None,
    );
    let rows = run(&executor, &plan);
    assert_eq!(rows.len(), 7);
    for id in [1, 3] {
        let matches: Vec<_> = rows
            .iter()
            .filter(|row| row[0] == Datum::Int4(id))
            .map(|row| row[3].clone())
            .collect();
        assert_eq!(matches, vec![Datum::Int4(11), Datum::Int4(12)]);
    }
    for id in [2, 4, 5] {
        let unmatched: Vec<_> = rows
            .iter()
            .filter(|row| row[0] == Datum::Int4(id))
            .collect();
        assert_eq!(unmatched.len(), 1);
        assert_eq!(&unmatched[0][3..], &[Datum::Null, Datum::Null]);
    }
}

#[test]
fn hash_join_streams_high_fanout_across_batches_with_tids() {
    let mut executor = Executor::with_config(ExecConfig::with_batch_size(2));
    executor.add_in_memory_table(main_oid(), main_table());
    executor.add_in_memory_table(
        right_oid(),
        InMemoryTable::from_rows(
            right_schema(),
            (0..7)
                .map(|index| vec![Datum::Int4(1), Datum::Text(format!("item{index}"))])
                .collect(),
        )
        .unwrap(),
    );
    let probe = scan(main_oid(), 1, &main_schema());
    let mut probe_tids = std::collections::HashMap::new();
    for batch in executor.execute(&probe).unwrap() {
        for (index, row) in batch.rows().iter().enumerate() {
            let Datum::Int4(id) = &row[0] else {
                panic!("expected integer id");
            };
            probe_tids.insert(*id, batch.tid(index));
        }
    }
    for filter in [
        None,
        Some(compare(
            OpKind::Eq,
            var(2, 1, "fk", OID_INT4),
            int4_const(1),
        )),
    ] {
        let plan = hash_join(
            scan(right_oid(), 2, &right_schema()),
            probe.clone(),
            join_schema(),
            JoinType::Left,
            join_pairs(),
            filter,
        );
        let batches = executor.execute(&plan).unwrap();
        assert!(batches.iter().all(|batch| batch.len() <= 2));
        let mut rows = Vec::new();
        for batch in &batches {
            for (index, row) in batch.rows().into_iter().enumerate() {
                let Datum::Int4(id) = &row[0] else {
                    panic!("expected integer id");
                };
                assert_eq!(batch.tid(index), probe_tids[id]);
                rows.push(row);
            }
        }
        assert_eq!(rows.len(), 11);
        for (index, row) in rows[..7].iter().enumerate() {
            assert_eq!(row[0], Datum::Int4(1));
            assert_eq!(row[4], Datum::Text(format!("item{index}")));
        }
        for (index, row) in rows[7..].iter().enumerate() {
            assert_eq!(row[0], Datum::Int4(index as i32 + 2));
            assert_eq!(&row[3..], &[Datum::Null, Datum::Null]);
        }
    }
}

#[test]
fn hash_join_streaming_matches_filtered_path_across_join_types() {
    let mut executor =
        Executor::with_config(ExecConfig::with_batch_size(2).with_work_mem(1024 * 1024));
    executor.add_in_memory_table(main_oid(), main_table());
    executor.add_in_memory_table(
        right_oid(),
        InMemoryTable::from_rows(
            right_schema(),
            vec![
                vec![Datum::Int4(1), Datum::Text("a".into())],
                vec![Datum::Int4(1), Datum::Text("a".into())],
                vec![Datum::Int4(1), Datum::Text("b".into())],
                vec![Datum::Int4(3), Datum::Text("a".into())],
                vec![Datum::Int4(8), Datum::Null],
                vec![Datum::Null, Datum::Text("a".into())],
            ],
        )
        .unwrap(),
    );
    for build_first in [false, true] {
        for join_type in [
            JoinType::Inner,
            JoinType::Left,
            JoinType::Right,
            JoinType::Full,
            JoinType::Semi,
            JoinType::Anti,
        ] {
            for composite in [false, true] {
                for null_aware in [false, true] {
                    let (build, probe, mut pairs, probe_schema) = if build_first {
                        (
                            scan(main_oid(), 1, &main_schema()),
                            scan(right_oid(), 2, &right_schema()),
                            vec![(var(2, 1, "fk", OID_INT4), var(1, 1, "id", OID_INT4))],
                            right_schema(),
                        )
                    } else {
                        (
                            scan(right_oid(), 2, &right_schema()),
                            scan(main_oid(), 1, &main_schema()),
                            join_pairs(),
                            main_schema(),
                        )
                    };
                    if composite {
                        pairs[0].0 = op(OpKind::Add, pairs[0].0.clone(), int4_const(0), OID_INT4);
                        let pair = if build_first {
                            (var(2, 2, "label", OID_TEXT), var(1, 2, "grp", OID_TEXT))
                        } else {
                            (var(1, 2, "grp", OID_TEXT), var(2, 2, "label", OID_TEXT))
                        };
                        pairs.push(pair);
                    }
                    let schema = if matches!(join_type, JoinType::Semi | JoinType::Anti) {
                        probe_schema
                    } else {
                        join_schema()
                    };
                    let mut plan = hash_join(build, probe, schema, join_type, pairs, None);
                    let Plan::HashJoin(node) = &mut plan else {
                        unreachable!()
                    };
                    node.null_aware = null_aware;
                    let rows_and_tids = |plan: &Plan| {
                        executor
                            .execute(plan)
                            .unwrap()
                            .iter()
                            .flat_map(|batch| {
                                batch
                                    .rows()
                                    .into_iter()
                                    .enumerate()
                                    .map(|(index, row)| (row, batch.tid(index)))
                                    .collect::<Vec<_>>()
                            })
                            .collect::<Vec<_>>()
                    };
                    let streamed = rows_and_tids(&plan);
                    let Plan::HashJoin(node) = &mut plan else {
                        unreachable!()
                    };
                    node.join_filter = Some(compare(OpKind::Eq, int4_const(1), int4_const(1)));
                    assert_eq!(
                        streamed,
                        rows_and_tids(&plan),
                        "build_first={build_first} join_type={join_type:?} composite={composite} null_aware={null_aware}"
                    );
                }
            }
        }
    }
}

#[test]
fn hash_join_evaluates_all_probe_keys_before_limit() {
    let mut executor =
        Executor::with_config(ExecConfig::with_batch_size(4).with_work_mem(1024 * 1024));
    let probe_schema = vec![column("id", OID_INT4)];
    let build_schema = vec![column("fk", OID_INT4)];
    let mut schema = probe_schema.clone();
    schema.extend(build_schema.clone());
    executor.add_in_memory_table(
        main_oid(),
        InMemoryTable::from_rows(
            probe_schema.clone(),
            vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]],
        )
        .unwrap(),
    );
    executor.add_in_memory_table(
        right_oid(),
        InMemoryTable::from_rows(build_schema.clone(), vec![vec![Datum::Int4(-1)]]).unwrap(),
    );
    let key = op(
        OpKind::Div,
        var(1, 1, "id", OID_INT4),
        op(
            OpKind::Sub,
            var(1, 1, "id", OID_INT4),
            int4_const(2),
            OID_INT4,
        ),
        OID_INT4,
    );
    let plan = limit(
        hash_join(
            scan(right_oid(), 2, &build_schema),
            scan(main_oid(), 1, &probe_schema),
            schema.clone(),
            JoinType::Inner,
            vec![(key, var(2, 1, "fk", OID_INT4))],
            None,
        ),
        Some(1),
        0,
        &schema,
    );
    assert!(matches!(
        plan_error(&executor, &plan),
        ExecError::Function(FuncError::DivisionByZero)
    ));
}

#[test]
#[ignore = "manual hash-join first-batch scaling benchmark"]
fn benchmark_hash_join_high_fanout_first_batch() {
    let left = vec![column("id", OID_INT4), column("payload", OID_TEXT)];
    let right = vec![column("fk", OID_INT4)];
    let mut schema = left.clone();
    schema.extend(right.clone());
    let plan = limit(
        hash_join(
            scan(main_oid(), 1, &left),
            scan(right_oid(), 2, &right),
            schema.clone(),
            JoinType::Inner,
            vec![(var(2, 1, "fk", OID_INT4), var(1, 1, "id", OID_INT4))],
            None,
        ),
        Some(1),
        0,
        &schema,
    );
    for build_count in [100, 500, 2000] {
        let payload = "x".repeat(128);
        let build_rows = (0..build_count)
            .map(|_| vec![Datum::Int4(1), Datum::Text(payload.clone())])
            .collect();
        let probe_rows = (0..64).map(|_| vec![Datum::Int4(1)]).collect();
        let mut executor = Executor::with_config(ExecConfig::with_batch_size(64));
        executor.add_in_memory_table(
            main_oid(),
            InMemoryTable::from_rows(left.clone(), build_rows).unwrap(),
        );
        executor.add_in_memory_table(
            right_oid(),
            InMemoryTable::from_rows(right.clone(), probe_rows).unwrap(),
        );
        let mut timings = Vec::new();
        for _ in 0..4 {
            let start = std::time::Instant::now();
            let rows = run(&executor, &plan);
            timings.push(start.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(
                rows,
                vec![vec![
                    Datum::Int4(1),
                    Datum::Text(payload.clone()),
                    Datum::Int4(1)
                ]]
            );
        }
        timings.remove(0);
        timings.sort_by(f64::total_cmp);
        eprintln!(
            "build_rows={build_count} probe_rows=64 output_rows_before_limit={} median_ms={:.3}",
            build_count * 64,
            timings[1]
        );
    }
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
