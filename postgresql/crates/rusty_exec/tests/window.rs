//! Window function tests.

use rusty_catalog::Oid;
use rusty_exec::{
    Batch, ExecConfig, ExecError, Executor, FrameBound, FrameExclusion, InMemoryTable, WindowExpr,
    WindowFrame, WindowFunction, WindowSpec,
};
use rusty_planner::cost::Cost;
use rusty_planner::plan::{
    Limit, NodeStats, Plan, PlanColumn, SeqScan, WindowAggPlan, WindowFuncPlan,
};
use rusty_planner::query::{
    AggregateExpr, Const, ConstValue, Expr, SortGroupClause, Var, WindowFrame as PlannerWindowFrame,
};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_INT4, OID_INT8, OID_NUMERIC, OID_TEXT};

fn relation_oid() -> Oid {
    Oid::new(16_384)
}

fn stats() -> NodeStats {
    NodeStats::new(Cost::new(0.0, 1.0), 1.0, 8)
}

fn column(name: &str, type_oid: u32) -> PlanColumn {
    PlanColumn::new(name, type_oid)
}

fn schema() -> Vec<PlanColumn> {
    vec![
        PlanColumn::new("id", OID_INT4),
        PlanColumn::new("grp", OID_TEXT),
        PlanColumn::new("value", OID_INT4),
    ]
}

fn table() -> InMemoryTable {
    InMemoryTable::from_rows(
        schema(),
        vec![
            vec![Datum::Int4(1), Datum::Text("a".into()), Datum::Int4(10)],
            vec![Datum::Int4(2), Datum::Text("b".into()), Datum::Int4(20)],
            vec![Datum::Int4(3), Datum::Text("a".into()), Datum::Int4(10)],
            vec![Datum::Int4(4), Datum::Null, Datum::Null],
            vec![Datum::Int4(5), Datum::Text("b".into()), Datum::Int4(20)],
            vec![Datum::Int4(6), Datum::Text("a".into()), Datum::Int4(60)],
        ],
    )
    .unwrap()
}

fn executor() -> Executor {
    let mut executor = Executor::new();
    executor.add_in_memory_table(relation_oid(), table());
    executor
}

fn configured(config: ExecConfig) -> Executor {
    let mut executor = Executor::with_config(config);
    executor.add_in_memory_table(relation_oid(), table());
    executor
}

fn scan() -> Plan {
    Plan::SeqScan(SeqScan {
        rte_index: 1,
        alias: "t".into(),
        relation_name: "t".into(),
        relation_oid: relation_oid(),
        filter: None,
        parallel_aware: false,
        schema: schema(),
        stats: stats(),
    })
}

fn empty_scan() -> Plan {
    Plan::Limit(Limit {
        input: Box::new(scan()),
        limit: Some(0),
        offset: 0,
        schema: schema(),
        stats: stats(),
    })
}

fn var(attno: i16, name: &str, ty: u32) -> Expr {
    Expr::Var(Var {
        varno: 1,
        varattno: attno,
        relation: "t".into(),
        name: name.into(),
        var_type: ty,
        varlevelsup: 0,
    })
}

fn id() -> Expr {
    var(1, "id", OID_INT4)
}

fn value() -> Expr {
    var(3, "value", OID_INT4)
}

fn int4_const(value: i32) -> Expr {
    Expr::Const(Const {
        value: ConstValue::Number(value.to_string()),
        const_type: OID_INT4,
    })
}

fn order(expr: Expr, ascending: bool, nulls_first: bool) -> SortGroupClause {
    SortGroupClause {
        expr,
        ascending,
        nulls_first,
    }
}

fn spec(partition: Vec<Expr>, order_by: Vec<SortGroupClause>) -> WindowSpec {
    WindowSpec::new(partition, order_by)
}

fn aggregate_function(
    name: &str,
    argument: Option<Expr>,
    star: bool,
    result_type: u32,
) -> WindowFunction {
    WindowFunction::Aggregate(AggregateExpr {
        name: name.into(),
        args: argument.into_iter().collect(),
        distinct: false,
        filter: None,
        order_by: Vec::new(),
        star,
        within_group: Vec::new(),
        result_type,
    })
}

fn int4(value: &Datum) -> i32 {
    match value {
        Datum::Int4(value) => *value,
        other => panic!("expected int4, got {other:?}"),
    }
}

/// Runs one window expression and returns `(id, result)` sorted by id.
fn run_one(executor: &Executor, function: WindowFunction, spec: WindowSpec) -> Vec<(i32, Datum)> {
    let batches = executor
        .execute_window(&scan(), &[WindowExpr::new("w", function, spec)])
        .unwrap();
    let mut pairs: Vec<(i32, Datum)> = batches
        .iter()
        .flat_map(Batch::rows)
        .map(|row| (int4(&row[0]), row.last().unwrap().clone()))
        .collect();
    pairs.sort_by_key(|pair| pair.0);
    pairs
}

fn values(pairs: &[(i32, Datum)]) -> Vec<Datum> {
    pairs.iter().map(|pair| pair.1.clone()).collect()
}

#[test]
fn row_number_partitions_and_orders() {
    let executor = executor();
    let result = run_one(
        &executor,
        WindowFunction::RowNumber,
        spec(
            vec![var(2, "grp", OID_TEXT)],
            vec![order(id(), true, false)],
        ),
    );
    assert_eq!(
        values(&result),
        vec![
            Datum::Int8(1),
            Datum::Int8(1),
            Datum::Int8(2),
            Datum::Int8(1),
            Datum::Int8(2),
            Datum::Int8(3),
        ]
    );
}

#[test]
fn rank_and_dense_rank_handle_peers() {
    let executor = executor();
    let rank = run_one(
        &executor,
        WindowFunction::Rank,
        spec(Vec::new(), vec![order(value(), true, false)]),
    );
    assert_eq!(
        values(&rank),
        vec![
            Datum::Int8(1),
            Datum::Int8(3),
            Datum::Int8(1),
            Datum::Int8(6),
            Datum::Int8(3),
            Datum::Int8(5),
        ]
    );
    let dense = run_one(
        &executor,
        WindowFunction::DenseRank,
        spec(Vec::new(), vec![order(value(), true, false)]),
    );
    assert_eq!(
        values(&dense),
        vec![
            Datum::Int8(1),
            Datum::Int8(2),
            Datum::Int8(1),
            Datum::Int8(4),
            Datum::Int8(2),
            Datum::Int8(3),
        ]
    );
}

#[test]
fn percent_rank_and_cume_dist() {
    let executor = executor();
    let percent = run_one(
        &executor,
        WindowFunction::PercentRank,
        spec(Vec::new(), vec![order(value(), true, false)]),
    );
    let expected = [0.0, 0.4, 0.0, 1.0, 0.4, 0.8];
    for (pair, expected) in percent.iter().zip(expected) {
        assert_eq!(pair.1, Datum::Float8(expected), "id {}", pair.0);
    }
    let cume = run_one(
        &executor,
        WindowFunction::CumeDist,
        spec(Vec::new(), vec![order(value(), true, false)]),
    );
    let expected = [2.0 / 6.0, 4.0 / 6.0, 2.0 / 6.0, 1.0, 4.0 / 6.0, 5.0 / 6.0];
    for (pair, expected) in cume.iter().zip(expected) {
        assert_eq!(pair.1, Datum::Float8(expected), "id {}", pair.0);
    }
}

#[test]
fn ntile_distributes_remainder_first() {
    let executor = executor();
    let result = run_one(
        &executor,
        WindowFunction::Ntile(int4_const(4)),
        spec(Vec::new(), vec![order(id(), true, false)]),
    );
    assert_eq!(
        values(&result),
        vec![
            Datum::Int4(1),
            Datum::Int4(1),
            Datum::Int4(2),
            Datum::Int4(2),
            Datum::Int4(3),
            Datum::Int4(4),
        ]
    );
}

#[test]
fn lag_and_lead_stay_inside_partitions() {
    let executor = executor();
    let lag = run_one(
        &executor,
        WindowFunction::Lag {
            expr: value(),
            offset: None,
            default: None,
        },
        spec(
            vec![var(2, "grp", OID_TEXT)],
            vec![order(id(), true, false)],
        ),
    );
    assert_eq!(
        values(&lag),
        vec![
            Datum::Null,
            Datum::Null,
            Datum::Int4(10),
            Datum::Null,
            Datum::Int4(20),
            Datum::Int4(10),
        ]
    );
    let lead = run_one(
        &executor,
        WindowFunction::Lead {
            expr: value(),
            offset: None,
            default: Some(int4_const(-1)),
        },
        spec(
            vec![var(2, "grp", OID_TEXT)],
            vec![order(id(), true, false)],
        ),
    );
    assert_eq!(
        values(&lead),
        vec![
            Datum::Int4(10),
            Datum::Int4(20),
            Datum::Int4(60),
            Datum::Int4(-1),
            Datum::Int4(-1),
            Datum::Int4(-1),
        ]
    );
}

#[test]
fn null_offsets_make_lag_lead_ntile_and_nth_value_null() {
    let executor = executor();
    let null_int = Expr::Const(Const {
        value: ConstValue::Null,
        const_type: OID_INT4,
    });
    let ordered = || spec(Vec::new(), vec![order(id(), true, false)]);
    for function in [
        WindowFunction::Lag {
            expr: value(),
            offset: Some(null_int.clone()),
            default: Some(int4_const(99)),
        },
        WindowFunction::Lead {
            expr: value(),
            offset: Some(null_int.clone()),
            default: Some(int4_const(99)),
        },
        WindowFunction::NthValue {
            expr: value(),
            n: null_int.clone(),
        },
        WindowFunction::Ntile(null_int.clone()),
    ] {
        let result = run_one(&executor, function, ordered());
        assert!(
            values(&result).iter().all(Datum::is_null),
            "NULL argument must produce NULL results"
        );
    }
}

#[test]
fn first_value_and_default_last_value() {
    let executor = executor();
    let first = run_one(
        &executor,
        WindowFunction::FirstValue(value()),
        spec(Vec::new(), vec![order(id(), true, false)]),
    );
    assert!(values(&first).iter().all(|value| value == &Datum::Int4(10)));

    let last = run_one(
        &executor,
        WindowFunction::LastValue(value()),
        spec(Vec::new(), vec![order(id(), true, false)]),
    );
    assert_eq!(
        values(&last),
        vec![
            Datum::Int4(10),
            Datum::Int4(20),
            Datum::Int4(10),
            Datum::Null,
            Datum::Int4(20),
            Datum::Int4(60),
        ]
    );
}

#[test]
fn last_value_over_the_whole_partition() {
    let executor = executor();
    let frame = WindowFrame::rows(
        FrameBound::UnboundedPreceding,
        FrameBound::UnboundedFollowing,
    );
    let last = run_one(
        &executor,
        WindowFunction::LastValue(value()),
        spec(Vec::new(), vec![order(id(), true, false)]).with_frame(frame),
    );
    assert!(values(&last).iter().all(|value| value == &Datum::Int4(60)));
}

#[test]
fn nth_value_reads_within_the_frame() {
    let executor = executor();
    let frame = WindowFrame::rows(
        FrameBound::UnboundedPreceding,
        FrameBound::UnboundedFollowing,
    );
    let second = run_one(
        &executor,
        WindowFunction::NthValue {
            expr: value(),
            n: int4_const(2),
        },
        spec(Vec::new(), vec![order(id(), true, false)]).with_frame(frame),
    );
    assert!(
        values(&second)
            .iter()
            .all(|value| value == &Datum::Int4(20))
    );
    let missing = run_one(
        &executor,
        WindowFunction::NthValue {
            expr: value(),
            n: int4_const(99),
        },
        spec(Vec::new(), vec![order(id(), true, false)]).with_frame(frame),
    );
    assert!(values(&missing).iter().all(Datum::is_null));
}

#[test]
fn running_sum_over_rows_frame() {
    let executor = executor();
    let frame = WindowFrame::rows(FrameBound::UnboundedPreceding, FrameBound::CurrentRow);
    let result = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(id(), true, false)]).with_frame(frame),
    );
    assert_eq!(
        values(&result),
        vec![
            Datum::Int8(10),
            Datum::Int8(30),
            Datum::Int8(40),
            Datum::Int8(40),
            Datum::Int8(60),
            Datum::Int8(120),
        ]
    );
}

#[test]
fn sliding_rows_frame() {
    let executor = executor();
    let frame = WindowFrame::rows(FrameBound::preceding(1), FrameBound::following(1));
    let result = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(id(), true, false)]).with_frame(frame),
    );
    assert_eq!(
        values(&result),
        vec![
            Datum::Int8(30),
            Datum::Int8(40),
            Datum::Int8(30),
            Datum::Int8(30),
            Datum::Int8(80),
            Datum::Int8(80),
        ]
    );
}

#[test]
fn range_frame_uses_peer_groups() {
    let executor = executor();
    let result = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(value(), true, false)]),
    );
    // Sorted values: 10, 10, 20, 20, 60, NULL. A peer group shares its sum.
    let expected = [
        Datum::Int8(20),
        Datum::Int8(60),
        Datum::Int8(20),
        Datum::Int8(120),
        Datum::Int8(60),
        Datum::Int8(120),
    ];
    for (pair, expected) in result.iter().zip(expected) {
        assert_eq!(pair.1, expected, "id {}", pair.0);
    }
}

#[test]
fn range_current_row_selects_only_peers() {
    let executor = executor();
    let frame = WindowFrame::range(FrameBound::CurrentRow, FrameBound::CurrentRow);
    let result = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(value(), true, false)]).with_frame(frame),
    );
    let expected = [
        Datum::Int8(20),
        Datum::Int8(40),
        Datum::Int8(20),
        Datum::Null,
        Datum::Int8(40),
        Datum::Int8(60),
    ];
    for (pair, expected) in result.iter().zip(expected) {
        assert_eq!(pair.1, expected, "id {}", pair.0);
    }
}

#[test]
fn range_with_offset_is_supported() {
    let executor = executor();
    let frame = WindowFrame::range(FrameBound::preceding(1), FrameBound::CurrentRow);
    let result = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(id(), true, false)]).with_frame(frame),
    );
    assert_eq!(
        values(&result),
        vec![
            Datum::Int8(10),
            Datum::Int8(30),
            Datum::Int8(30),
            Datum::Int8(10),
            Datum::Int8(20),
            Datum::Int8(80),
        ]
    );
}

#[test]
fn partition_aggregates() {
    let executor = executor();
    let partition = vec![var(2, "grp", OID_TEXT)];

    let sum = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(partition.clone(), Vec::new()),
    );
    assert_eq!(
        values(&sum),
        vec![
            Datum::Int8(80),
            Datum::Int8(40),
            Datum::Int8(80),
            Datum::Null,
            Datum::Int8(40),
            Datum::Int8(80),
        ]
    );

    let count = run_one(
        &executor,
        aggregate_function("count", None, true, OID_INT8),
        spec(partition.clone(), Vec::new()),
    );
    assert_eq!(
        values(&count),
        vec![
            Datum::Int8(3),
            Datum::Int8(2),
            Datum::Int8(3),
            Datum::Int8(1),
            Datum::Int8(2),
            Datum::Int8(3),
        ]
    );

    let min = run_one(
        &executor,
        aggregate_function("min", Some(value()), false, OID_INT4),
        spec(partition.clone(), Vec::new()),
    );
    assert_eq!(
        values(&min),
        vec![
            Datum::Int4(10),
            Datum::Int4(20),
            Datum::Int4(10),
            Datum::Null,
            Datum::Int4(20),
            Datum::Int4(10),
        ]
    );

    let max = run_one(
        &executor,
        aggregate_function("max", Some(value()), false, OID_INT4),
        spec(partition.clone(), Vec::new()),
    );
    assert_eq!(
        values(&max),
        vec![
            Datum::Int4(60),
            Datum::Int4(20),
            Datum::Int4(60),
            Datum::Null,
            Datum::Int4(20),
            Datum::Int4(60),
        ]
    );

    let avg = run_one(
        &executor,
        aggregate_function("avg", Some(value()), false, OID_NUMERIC),
        spec(partition, Vec::new()),
    );
    assert!(avg.iter().all(|pair| {
        if pair.0 == 4 {
            pair.1.is_null()
        } else {
            !pair.1.is_null()
        }
    }));
}

#[test]
fn empty_input_produces_no_window_rows() {
    let executor = executor();
    let batches = executor
        .execute_window(
            &empty_scan(),
            &[WindowExpr::new(
                "w",
                WindowFunction::RowNumber,
                spec(Vec::new(), Vec::new()),
            )],
        )
        .unwrap();
    assert!(batches.is_empty());
}

#[test]
fn window_memory_limit_is_a_clean_error() {
    let executor = configured(ExecConfig::default().with_work_mem(1));
    let error = executor
        .execute_window(
            &scan(),
            &[WindowExpr::new(
                "w",
                WindowFunction::RowNumber,
                spec(Vec::new(), Vec::new()),
            )],
        )
        .unwrap_err();
    assert!(matches!(error, ExecError::OutOfMemory { .. }));
}

#[test]
fn window_is_batch_size_invariant() {
    let function = aggregate_function("sum", Some(value()), false, OID_INT8);
    let window_spec = spec(
        vec![var(2, "grp", OID_TEXT)],
        vec![order(id(), true, false)],
    );
    let small = configured(ExecConfig::row_mode())
        .execute_window(
            &scan(),
            &[WindowExpr::new("w", function.clone(), window_spec.clone())],
        )
        .unwrap();
    let large = configured(ExecConfig::with_batch_size(1024))
        .execute_window(&scan(), &[WindowExpr::new("w", function, window_spec)])
        .unwrap();
    let rows =
        |batches: &[Batch]| -> Vec<Vec<Datum>> { batches.iter().flat_map(Batch::rows).collect() };
    assert_eq!(rows(&small), rows(&large));
}

#[test]
fn null_ordering_changes_ranking() {
    let executor = executor();
    let nulls_last = run_one(
        &executor,
        WindowFunction::Rank,
        spec(
            Vec::new(),
            vec![order(var(2, "grp", OID_TEXT), true, false)],
        ),
    );
    let nulls_first = run_one(
        &executor,
        WindowFunction::Rank,
        spec(Vec::new(), vec![order(var(2, "grp", OID_TEXT), true, true)]),
    );
    let last_for_4 = nulls_last.iter().find(|pair| pair.0 == 4).unwrap();
    let first_for_4 = nulls_first.iter().find(|pair| pair.0 == 4).unwrap();
    assert_eq!(last_for_4.1, Datum::Int8(6));
    assert_eq!(first_for_4.1, Datum::Int8(1));
}

#[test]
fn multiple_windows_in_one_node() {
    let executor = executor();
    let batches = executor
        .execute_window(
            &scan(),
            &[
                WindowExpr::new(
                    "rn",
                    WindowFunction::RowNumber,
                    spec(Vec::new(), vec![order(id(), true, false)]),
                ),
                WindowExpr::new(
                    "rank",
                    WindowFunction::Rank,
                    spec(Vec::new(), vec![order(value(), true, false)]),
                ),
            ],
        )
        .unwrap();
    let rows: Vec<Vec<Datum>> = batches.iter().flat_map(Batch::rows).collect();
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[0][3], Datum::Int8(1));
    assert_eq!(rows[0][4], Datum::Int8(1));
    assert_eq!(rows[1][3], Datum::Int8(2));
    assert_eq!(rows[1][4], Datum::Int8(3));
}

#[test]
fn rows_current_row_frame_is_one_row() {
    let executor = executor();
    let frame = WindowFrame::rows(FrameBound::CurrentRow, FrameBound::CurrentRow);
    let first = run_one(
        &executor,
        WindowFunction::FirstValue(value()),
        spec(Vec::new(), vec![order(id(), true, false)]).with_frame(frame),
    );
    assert_eq!(
        values(&first),
        vec![
            Datum::Int4(10),
            Datum::Int4(20),
            Datum::Int4(10),
            Datum::Null,
            Datum::Int4(20),
            Datum::Int4(60),
        ]
    );
}

#[test]
fn count_star_counts_rows_including_nulls() {
    let executor = executor();
    let count = run_one(
        &executor,
        aggregate_function("count", None, true, OID_INT8),
        spec(Vec::new(), Vec::new()),
    );
    assert_eq!(count.len(), 6);
    assert!(count.iter().all(|pair| pair.1 == Datum::Int8(6)));
}

fn run_windows(executor: &Executor, windows: &[WindowExpr]) -> Vec<Vec<Datum>> {
    executor
        .execute_window(&scan(), windows)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect()
}

#[test]
fn groups_frame_uses_peer_groups() {
    let executor = executor();
    let frame = WindowFrame::groups(FrameBound::preceding(1), FrameBound::following(1));
    let result = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(value(), true, false)]).with_frame(frame),
    );
    assert_eq!(
        values(&result),
        vec![
            Datum::Int8(60),
            Datum::Int8(120),
            Datum::Int8(60),
            Datum::Int8(60),
            Datum::Int8(120),
            Datum::Int8(100),
        ]
    );
}

#[test]
fn groups_unbounded_through_current() {
    let executor = executor();
    let frame = WindowFrame::groups(FrameBound::UnboundedPreceding, FrameBound::CurrentRow);
    let result = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(value(), true, false)]).with_frame(frame),
    );
    assert_eq!(
        values(&result),
        vec![
            Datum::Int8(20),
            Datum::Int8(60),
            Datum::Int8(20),
            Datum::Int8(120),
            Datum::Int8(60),
            Datum::Int8(120),
        ]
    );
}

#[test]
fn range_offset_frame_ascending() {
    let executor = executor();
    let frame = WindowFrame::range(FrameBound::preceding(5), FrameBound::following(5));
    let result = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(value(), true, false)]).with_frame(frame),
    );
    let expected = [
        Datum::Int8(20),
        Datum::Int8(40),
        Datum::Int8(20),
        Datum::Null,
        Datum::Int8(40),
        Datum::Int8(60),
    ];
    for (pair, expected) in result.iter().zip(expected) {
        assert_eq!(pair.1, expected, "id {}", pair.0);
    }
}

#[test]
fn range_offset_frame_with_nulls_first() {
    let executor = executor();
    let frame = WindowFrame::range(FrameBound::preceding(5), FrameBound::following(5));
    let expected = [
        Datum::Int4(10),
        Datum::Int4(20),
        Datum::Int4(10),
        Datum::Null,
        Datum::Int4(20),
        Datum::Int4(60),
    ];
    for ascending in [true, false] {
        let result = run_one(
            &executor,
            aggregate_function("min", Some(value()), false, OID_INT4),
            spec(Vec::new(), vec![order(value(), ascending, true)]).with_frame(frame),
        );
        for (pair, expected) in result.iter().zip(expected.iter()) {
            assert_eq!(&pair.1, expected, "id {}, ascending={ascending}", pair.0);
        }
    }
}

#[test]
fn range_offset_empty_frame_with_exclusion() {
    let executor = executor();
    let frame = WindowFrame::range(FrameBound::preceding(5), FrameBound::preceding(5))
        .with_exclusion(FrameExclusion::CurrentRow);
    let result = run_one(
        &executor,
        aggregate_function("count", None, true, OID_INT8),
        spec(Vec::new(), vec![order(value(), true, false)]).with_frame(frame),
    );
    assert_eq!(values(&result), vec![Datum::Int8(0); 6],);
}

#[test]
fn range_offset_frame_descending() {
    let executor = executor();
    let frame = WindowFrame::range(FrameBound::preceding(5), FrameBound::following(5));
    let result = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(value(), false, false)]).with_frame(frame),
    );
    let expected = [
        Datum::Int8(20),
        Datum::Int8(40),
        Datum::Int8(20),
        Datum::Null,
        Datum::Int8(40),
        Datum::Int8(60),
    ];
    for (pair, expected) in result.iter().zip(expected) {
        assert_eq!(pair.1, expected, "id {}", pair.0);
    }
}

#[test]
fn exclude_current_row() {
    let executor = executor();
    let frame = WindowFrame::rows(FrameBound::preceding(1), FrameBound::following(1))
        .with_exclusion(FrameExclusion::CurrentRow);
    let result = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(id(), true, false)]).with_frame(frame),
    );
    assert_eq!(
        values(&result),
        vec![
            Datum::Int8(20),
            Datum::Int8(20),
            Datum::Int8(20),
            Datum::Int8(30),
            Datum::Int8(60),
            Datum::Int8(20),
        ]
    );
}

#[test]
fn exclude_group() {
    let executor = executor();
    let frame = WindowFrame::range(
        FrameBound::UnboundedPreceding,
        FrameBound::UnboundedFollowing,
    )
    .with_exclusion(FrameExclusion::Group);
    let result = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(value(), true, false)]).with_frame(frame),
    );
    assert_eq!(
        values(&result),
        vec![
            Datum::Int8(100),
            Datum::Int8(80),
            Datum::Int8(100),
            Datum::Int8(120),
            Datum::Int8(80),
            Datum::Int8(60),
        ]
    );
}

#[test]
fn exclude_ties() {
    let executor = executor();
    let frame = WindowFrame::range(
        FrameBound::UnboundedPreceding,
        FrameBound::UnboundedFollowing,
    )
    .with_exclusion(FrameExclusion::Ties);
    let result = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(value(), true, false)]).with_frame(frame),
    );
    assert_eq!(
        values(&result),
        vec![
            Datum::Int8(110),
            Datum::Int8(100),
            Datum::Int8(110),
            Datum::Int8(120),
            Datum::Int8(100),
            Datum::Int8(120),
        ]
    );
}

#[test]
fn sliding_avg_uses_inverse_transitions() {
    let executor = executor();
    let frame = WindowFrame::rows(FrameBound::preceding(1), FrameBound::following(1));
    let result = run_one(
        &executor,
        aggregate_function("avg", Some(value()), false, OID_NUMERIC),
        spec(Vec::new(), vec![order(id(), true, false)]).with_frame(frame),
    );
    let rendered = values(&result)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let expected = ["15", "13.333", "15", "15", "40", "40"];
    for (value, expected) in rendered.iter().zip(expected) {
        assert!(
            value.starts_with(expected),
            "expected {expected}, got {value}"
        );
    }
}

#[test]
fn sliding_count_counts_non_null_values() {
    let executor = executor();
    let frame = WindowFrame::rows(FrameBound::preceding(1), FrameBound::following(1));
    let result = run_one(
        &executor,
        aggregate_function("count", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(id(), true, false)]).with_frame(frame),
    );
    assert_eq!(
        values(&result),
        vec![
            Datum::Int8(2),
            Datum::Int8(3),
            Datum::Int8(2),
            Datum::Int8(2),
            Datum::Int8(2),
            Datum::Int8(2),
        ]
    );
}

#[test]
fn sliding_min_and_max_use_the_fallback() {
    let executor = executor();
    let frame = WindowFrame::rows(FrameBound::preceding(1), FrameBound::following(1));
    let min = run_one(
        &executor,
        aggregate_function("min", Some(value()), false, OID_INT4),
        spec(Vec::new(), vec![order(id(), true, false)]).with_frame(frame),
    );
    assert_eq!(
        values(&min),
        vec![
            Datum::Int4(10),
            Datum::Int4(10),
            Datum::Int4(10),
            Datum::Int4(10),
            Datum::Int4(20),
            Datum::Int4(20),
        ]
    );
    let max = run_one(
        &executor,
        aggregate_function("max", Some(value()), false, OID_INT4),
        spec(Vec::new(), vec![order(id(), true, false)]).with_frame(frame),
    );
    assert_eq!(
        values(&max),
        vec![
            Datum::Int4(20),
            Datum::Int4(20),
            Datum::Int4(20),
            Datum::Int4(20),
            Datum::Int4(60),
            Datum::Int4(60),
        ]
    );
}

#[test]
fn inverse_and_fallback_agree() {
    let executor = executor();
    let frame = WindowFrame::rows(FrameBound::preceding(1), FrameBound::following(1));
    let inverse = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(id(), true, false)]).with_frame(frame),
    );
    let fallback = run_one(
        &executor,
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(id(), true, false)])
            .with_frame(frame.with_exclusion(FrameExclusion::Ties)),
    );
    assert_eq!(values(&inverse), values(&fallback));
}

#[test]
fn multiple_functions_share_one_spec() {
    let executor = executor();
    let shared = spec(Vec::new(), vec![order(id(), true, false)]);
    let rows = run_windows(
        &executor,
        &[
            WindowExpr::new("rn", WindowFunction::RowNumber, shared.clone()),
            WindowExpr::new(
                "running",
                aggregate_function("sum", Some(value()), false, OID_INT8),
                shared,
            ),
        ],
    );
    assert_eq!(rows[0][3], Datum::Int8(1));
    assert_eq!(rows[0][4], Datum::Int8(10));
    assert_eq!(rows[5][3], Datum::Int8(6));
    assert_eq!(rows[5][4], Datum::Int8(120));
}

#[test]
fn frame_evaluation_is_batch_size_invariant() {
    let windows = [WindowExpr::new(
        "w",
        aggregate_function("sum", Some(value()), false, OID_INT8),
        spec(Vec::new(), vec![order(value(), true, false)]).with_frame(
            WindowFrame::groups(FrameBound::preceding(1), FrameBound::following(1))
                .with_exclusion(FrameExclusion::Ties),
        ),
    )];
    let small = run_windows(&configured(ExecConfig::row_mode()), &windows);
    let large = run_windows(&configured(ExecConfig::with_batch_size(1024)), &windows);
    assert_eq!(small, large);
}

#[test]
fn partition_spill_preserves_rows() {
    let window = WindowExpr::new(
        "rn",
        WindowFunction::RowNumber,
        spec(
            vec![var(2, "grp", OID_TEXT)],
            vec![order(id(), true, false)],
        ),
    );
    let in_memory = {
        let executor = executor();
        executor
            .execute_window(&scan(), std::slice::from_ref(&window))
            .unwrap()
    };
    let spilled = {
        let executor = configured(ExecConfig::default().with_work_mem(400));
        executor
            .execute_window(&scan(), std::slice::from_ref(&window))
            .unwrap()
    };
    let rows =
        |batches: &[Batch]| -> Vec<Vec<Datum>> { batches.iter().flat_map(Batch::rows).collect() };
    assert_eq!(rows(&in_memory), rows(&spilled));
}

#[test]
fn planner_window_agg_compiles_its_function_list() {
    let executor = executor();
    let plan = Plan::WindowAgg(WindowAggPlan {
        input: Box::new(scan()),
        partition_by: vec![var(2, "grp", OID_TEXT)],
        order_by: vec![order(id(), true, false)],
        functions: vec![WindowFuncPlan {
            name: "row_number".into(),
            args: Vec::new(),
            filter: None,
            star: false,
            frame: PlannerWindowFrame::default_for(true),
            frame_descriptor: rusty_planner::query::FrameDescriptor::compile(
                &PlannerWindowFrame::default_for(true),
                true,
            ),
            result_type: OID_INT8,
        }],
        schema: vec![
            column("id", OID_INT4),
            column("grp", OID_TEXT),
            column("value", OID_INT4),
            column("row_number", OID_INT8),
        ],
        stats: stats(),
    });
    let rows = executor
        .execute(&plan)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .map(|row| row[3].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        vec![
            Datum::Int8(1),
            Datum::Int8(1),
            Datum::Int8(2),
            Datum::Int8(1),
            Datum::Int8(2),
            Datum::Int8(3),
        ]
    );
}

#[test]
fn push_window_matches_pull_window() {
    let executor = executor();
    let plan = Plan::WindowAgg(WindowAggPlan {
        input: Box::new(scan()),
        partition_by: vec![var(2, "grp", OID_TEXT)],
        order_by: vec![order(id(), true, false)],
        functions: vec![
            WindowFuncPlan {
                name: "row_number".into(),
                args: Vec::new(),
                filter: None,
                star: false,
                frame: PlannerWindowFrame::default_for(true),
                frame_descriptor: rusty_planner::query::FrameDescriptor::compile(
                    &PlannerWindowFrame::default_for(true),
                    true,
                ),
                result_type: OID_INT8,
            },
            WindowFuncPlan {
                name: "sum".into(),
                args: vec![value()],
                filter: None,
                star: false,
                frame: PlannerWindowFrame::default_for(true),
                frame_descriptor: rusty_planner::query::FrameDescriptor::compile(
                    &PlannerWindowFrame::default_for(true),
                    true,
                ),
                result_type: OID_INT8,
            },
        ],
        schema: vec![
            column("id", OID_INT4),
            column("grp", OID_TEXT),
            column("value", OID_INT4),
            column("row_number", OID_INT8),
            column("sum", OID_INT8),
        ],
        stats: stats(),
    });
    let pull: Vec<Vec<Datum>> = executor
        .execute(&plan)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect();
    let push: Vec<Vec<Datum>> = executor
        .execute_push(&plan)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect();
    assert_eq!(pull, push);
    assert_eq!(pull.len(), 6);
}
