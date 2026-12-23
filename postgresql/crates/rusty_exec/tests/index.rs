//! Index scan, index-only scan and bitmap heap scan tests.

use rusty_catalog::Oid;
use rusty_exec::{
    Batch, ExecConfig, ExecError, Executor, InMemoryIndex, KeyBound, KeyRange, Tid, TidBitmap,
};
use rusty_mvcc::{CommandId, Snapshot, TransactionId};
use rusty_planner::cost::Cost;
use rusty_planner::plan::{
    BitmapHeapScan, BitmapIndexScan, Filter, IndexOnlyScan, IndexScan, NodeStats, Plan, PlanColumn,
    SeqScan,
};
use rusty_planner::query::{BoolOp, Const, ConstValue, Expr, OpKind, Var};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT4, OID_TEXT};

fn table_oid() -> Oid {
    Oid::new(16_384)
}

fn index_oid() -> Oid {
    Oid::new(20_000)
}

fn stats() -> NodeStats {
    NodeStats::new(Cost::new(0.0, 1.0), 1.0, 8)
}

fn schema() -> Vec<PlanColumn> {
    vec![
        PlanColumn::new("id", OID_INT4),
        PlanColumn::new("grp", OID_TEXT),
        PlanColumn::new("value", OID_INT4),
    ]
}

fn rows() -> Vec<Vec<Datum>> {
    vec![
        vec![Datum::Int4(1), Datum::Text("a".into()), Datum::Int4(10)],
        vec![Datum::Int4(2), Datum::Text("b".into()), Datum::Int4(20)],
        vec![Datum::Int4(2), Datum::Text("b".into()), Datum::Int4(25)],
        vec![Datum::Int4(3), Datum::Text("a".into()), Datum::Int4(30)],
        vec![Datum::Int4(4), Datum::Text("c".into()), Datum::Int4(40)],
        vec![Datum::Int4(5), Datum::Text("c".into()), Datum::Int4(50)],
        vec![Datum::Null, Datum::Text("d".into()), Datum::Int4(60)],
    ]
}

fn table() -> rusty_exec::InMemoryTable {
    rusty_exec::InMemoryTable::from_rows(schema(), rows()).unwrap()
}

fn index_on(column: usize, covering: bool) -> InMemoryIndex {
    let mut index = if covering {
        InMemoryIndex::new(schema())
    } else {
        InMemoryIndex::new(Vec::new())
    };
    for (position, row) in rows().iter().enumerate() {
        let tid = Tid::new(position as u64);
        if covering {
            index.insert_covering(row[column].clone(), tid, row.clone());
        } else {
            index.insert(row[column].clone(), tid);
        }
    }
    index
}

fn executor(index: InMemoryIndex) -> Executor {
    executor_config(index, ExecConfig::default())
}

fn executor_config(index: InMemoryIndex, config: ExecConfig) -> Executor {
    let mut executor = Executor::with_config(config);
    executor.add_in_memory_table(table_oid(), table());
    executor.register_index(index_oid(), index);
    executor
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

fn var(attno: i16, name: &str, type_oid: u32) -> Expr {
    Expr::Var(Var {
        varno: 1,
        varattno: attno,
        relation: "t".into(),
        name: name.into(),
        var_type: type_oid,
        varlevelsup: 0,
    })
}

fn id() -> Expr {
    var(1, "id", OID_INT4)
}

fn grp() -> Expr {
    var(2, "grp", OID_TEXT)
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

fn text_const(value: &str) -> Expr {
    Expr::Const(Const {
        value: ConstValue::String(value.into()),
        const_type: OID_TEXT,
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

fn and(args: Vec<Expr>) -> Expr {
    Expr::Bool {
        op: BoolOp::And,
        args,
    }
}

fn seq_scan() -> Plan {
    Plan::SeqScan(SeqScan {
        rte_index: 1,
        alias: "t".into(),
        relation_name: "t".into(),
        relation_oid: table_oid(),
        filter: None,
        parallel_aware: false,
        schema: schema(),
        stats: stats(),
    })
}

fn seq_plan(predicate: Option<Expr>) -> Plan {
    match predicate {
        Some(predicate) => Plan::Filter(Filter {
            input: Box::new(seq_scan()),
            predicate,
            schema: schema(),
            stats: stats(),
        }),
        None => seq_scan(),
    }
}

fn index_scan_plan(index_cond: Vec<Expr>, filter: Option<Expr>) -> Plan {
    Plan::IndexScan(IndexScan {
        rte_index: 1,
        alias: "t".into(),
        relation_name: "t".into(),
        relation_oid: table_oid(),
        index_name: "idx".into(),
        index_oid: index_oid(),
        index_cond,
        filter,
        pathkeys: Vec::new(),
        schema: schema(),
        stats: stats(),
    })
}

fn index_only_plan(index_cond: Vec<Expr>, filter: Option<Expr>) -> Plan {
    Plan::IndexOnlyScan(IndexOnlyScan {
        rte_index: 1,
        alias: "t".into(),
        relation_name: "t".into(),
        relation_oid: table_oid(),
        index_name: "idx".into(),
        index_oid: index_oid(),
        index_cond,
        filter,
        pathkeys: Vec::new(),
        heap_fetches: 0.0,
        schema: schema(),
        stats: stats(),
    })
}

fn bitmap_plan(index_cond: Vec<Expr>, recheck: Option<Expr>, filter: Option<Expr>) -> Plan {
    Plan::BitmapHeapScan(BitmapHeapScan {
        input: Box::new(Plan::BitmapIndexScan(BitmapIndexScan {
            index_name: "idx".into(),
            index_oid: index_oid(),
            index_cond,
            stats: stats(),
        })),
        alias: "t".into(),
        relation_name: "t".into(),
        relation_oid: table_oid(),
        recheck_cond: recheck,
        filter,
        schema: schema(),
        stats: stats(),
    })
}

fn combined(conditions: &[Expr], filter: Option<&Expr>) -> Option<Expr> {
    let mut all = conditions.to_vec();
    if let Some(filter) = filter {
        all.push(filter.clone());
    }
    match all.len() {
        0 => None,
        1 => Some(all.remove(0)),
        _ => Some(and(all)),
    }
}

fn assert_matches_seq(
    executor: &Executor,
    index_plan: &Plan,
    conditions: &[Expr],
    filter: Option<&Expr>,
) {
    let expected = run(executor, &seq_plan(combined(conditions, filter)));
    let actual = run(executor, index_plan);
    assert_eq!(sorted(actual), sorted(expected));
}

#[test]
fn equality_index_scan_matches_seq_scan() {
    let executor = executor(index_on(0, false));
    let condition = compare(OpKind::Eq, id(), int4_const(2));
    let plan = index_scan_plan(vec![condition.clone()], None);
    assert_matches_seq(&executor, &plan, &[condition], None);
}

#[test]
fn range_index_scan_matches_seq_scan() {
    let executor = executor(index_on(0, false));
    let conditions = vec![
        compare(OpKind::GtEq, id(), int4_const(2)),
        compare(OpKind::LtEq, id(), int4_const(4)),
    ];
    let plan = index_scan_plan(conditions.clone(), None);
    assert_matches_seq(&executor, &plan, &conditions, None);
}

#[test]
fn in_list_index_scan_matches_seq_scan() {
    let executor = executor(index_on(0, false));
    let condition = Expr::InList {
        expr: Box::new(id()),
        list: vec![int4_const(1), int4_const(3), int4_const(5)],
        negated: false,
    };
    let plan = index_scan_plan(vec![condition.clone()], None);
    assert_matches_seq(&executor, &plan, &[condition], None);
}

#[test]
fn index_scan_ignores_conditions_on_later_index_columns() {
    let executor = executor(index_on(0, false));
    let equality = vec![
        compare(OpKind::Eq, id(), int4_const(2)),
        compare(OpKind::Eq, value(), int4_const(20)),
    ];
    let plan = index_scan_plan(equality.clone(), None);
    let result = run(&executor, &plan);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0][2], Datum::Int4(20));
    assert_matches_seq(&executor, &plan, &equality, None);

    let range = vec![
        compare(OpKind::GtEq, id(), int4_const(2)),
        compare(OpKind::Gt, value(), int4_const(25)),
    ];
    let plan = index_scan_plan(range.clone(), None);
    assert_matches_seq(&executor, &plan, &range, None);
}

#[test]
fn index_scan_returns_duplicate_keys() {
    let executor = executor(index_on(0, false));
    let plan = index_scan_plan(vec![compare(OpKind::Eq, id(), int4_const(2))], None);
    let result = run(&executor, &plan);
    assert_eq!(result.len(), 2);
    assert_eq!(result[0][2], Datum::Int4(20));
    assert_eq!(result[1][2], Datum::Int4(25));
}

#[test]
fn index_scan_handles_null_keys() {
    let executor = executor(index_on(0, false));
    let condition = Expr::IsNull {
        expr: Box::new(id()),
        negated: false,
    };
    let plan = index_scan_plan(vec![condition.clone()], None);
    let result = run(&executor, &plan);
    assert_eq!(result.len(), 1);
    assert!(result[0][0].is_null());
    assert_matches_seq(&executor, &plan, &[condition], None);
}

#[test]
fn index_scan_rechecks_residual_filter() {
    let executor = executor(index_on(0, false));
    let conditions = vec![compare(OpKind::GtEq, id(), int4_const(2))];
    let filter = compare(OpKind::Eq, grp(), text_const("b"));
    let plan = index_scan_plan(conditions.clone(), Some(filter.clone()));
    assert_matches_seq(&executor, &plan, &conditions, Some(&filter));
}

#[test]
fn index_scan_empty_range() {
    let executor = executor(index_on(0, false));
    let plan = index_scan_plan(vec![compare(OpKind::Gt, id(), int4_const(100))], None);
    assert!(run(&executor, &plan).is_empty());
}

#[test]
fn index_scan_is_batch_size_invariant() {
    let condition = compare(OpKind::GtEq, id(), int4_const(2));
    let plan = index_scan_plan(vec![condition], None);
    let small = run(
        &executor_config(index_on(0, false), ExecConfig::row_mode()),
        &plan,
    );
    let large = run(
        &executor_config(index_on(0, false), ExecConfig::with_batch_size(1024)),
        &plan,
    );
    assert_eq!(small, large);
}

#[test]
fn index_scan_memory_limit_is_a_clean_error() {
    let executor = executor_config(index_on(0, false), ExecConfig::default().with_work_mem(1));
    let plan = index_scan_plan(vec![compare(OpKind::Eq, id(), int4_const(2))], None);
    let error = executor.execute(&plan).unwrap_err();
    assert!(matches!(error, ExecError::OutOfMemory { .. }));
}

#[test]
fn missing_index_is_a_plan_error() {
    let mut executor = Executor::new();
    executor.add_in_memory_table(table_oid(), table());
    let plan = index_scan_plan(vec![compare(OpKind::Eq, id(), int4_const(2))], None);
    let error = executor.execute(&plan).unwrap_err();
    assert!(matches!(error, ExecError::Plan(_)));
}

#[test]
fn index_only_scan_avoids_heap_fetches() {
    let table = table();
    let mut executor = Executor::new();
    executor.add_in_memory_table(table_oid(), table.clone());
    executor.register_index(index_oid(), index_on(0, true));
    let condition = compare(OpKind::LtEq, id(), int4_const(3));
    let plan = index_only_plan(vec![condition.clone()], None);
    let result = run(&executor, &plan);
    assert_eq!(table.fetch_count(), 0);
    assert_eq!(result.len(), 4);
    let expected = run(&executor, &seq_plan(Some(condition)));
    assert_eq!(sorted(result), sorted(expected));
}

#[test]
fn index_only_scan_fetches_heap_for_visibility_when_needed() {
    let table = table();
    table.set_all_visible(false);
    let mut executor = Executor::new();
    executor.add_in_memory_table(table_oid(), table.clone());
    executor.register_index(index_oid(), index_on(0, true));
    let condition = compare(OpKind::LtEq, id(), int4_const(3));
    let plan = index_only_plan(vec![condition], None);
    let result = run(&executor, &plan);
    assert_eq!(table.fetch_count(), 4);
    assert_eq!(result.len(), 4);
}

#[test]
fn index_only_scan_applies_residual_filter() {
    let executor = executor(index_on(0, true));
    let condition = compare(OpKind::LtEq, id(), int4_const(5));
    let filter = compare(OpKind::Eq, grp(), text_const("a"));
    let plan = index_only_plan(vec![condition], Some(filter.clone()));
    let result = run(&executor, &plan);
    assert_eq!(result.len(), 2);
    assert!(result.iter().all(|row| row[1] == Datum::Text("a".into())));
}

#[test]
fn index_only_scan_rechecks_conditions_beyond_the_leading_column() {
    let executor = executor(index_on(0, true));
    let conditions = vec![
        compare(OpKind::Eq, id(), int4_const(2)),
        compare(OpKind::Eq, value(), int4_const(20)),
    ];
    let plan = index_only_plan(conditions.clone(), None);
    let result = run(&executor, &plan);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0][2], Datum::Int4(20));
    assert_matches_seq(&executor, &plan, &conditions, None);
}

#[test]
fn bitmap_heap_scan_returns_rows_in_physical_order() {
    let executor = executor(index_on(1, false));
    let plan = bitmap_plan(Vec::new(), None, None);
    let result = run(&executor, &plan);
    let ids: Vec<Datum> = result.iter().map(|row| row[0].clone()).collect();
    assert_eq!(
        ids,
        vec![
            Datum::Int4(1),
            Datum::Int4(2),
            Datum::Int4(2),
            Datum::Int4(3),
            Datum::Int4(4),
            Datum::Int4(5),
            Datum::Null,
        ]
    );
}

#[test]
fn bitmap_heap_scan_applies_recheck() {
    let executor = executor(index_on(1, false));
    let recheck = compare(OpKind::GtEq, id(), int4_const(3));
    let plan = bitmap_plan(Vec::new(), Some(recheck.clone()), None);
    let result = run(&executor, &plan);
    assert_eq!(result.len(), 3);
    assert_matches_seq(&executor, &plan, &[], Some(&recheck));
}

#[test]
fn bitmap_deduplicates_tuple_locations() {
    let mut index = InMemoryIndex::new(Vec::new());
    for (position, row) in rows().iter().enumerate() {
        index.insert(row[1].clone(), Tid::new(position as u64));
    }
    // The same tuple appears twice under the same key.
    index.insert(Datum::Text("a".into()), Tid::new(0));
    let executor = executor(index);
    let plan = bitmap_plan(Vec::new(), None, None);
    assert_eq!(run(&executor, &plan).len(), rows().len());
}

#[test]
fn index_scan_uses_the_configured_snapshot() {
    let mut index = index_on(0, false);
    index.insert_with_xmin(Datum::Int4(1), Tid::new(0), TransactionId::from_u32(10));
    let snapshot = Snapshot::new(
        TransactionId::from_u32(10),
        TransactionId::from_u32(20),
        vec![TransactionId::from_u32(10)],
        CommandId::INVALID,
    );
    let plan = index_scan_plan(vec![compare(OpKind::Eq, id(), int4_const(1))], None);
    let visible = run(&executor_config(index, ExecConfig::default()), &plan);
    let mut index = index_on(0, false);
    index.insert_with_xmin(Datum::Int4(1), Tid::new(0), TransactionId::from_u32(10));
    let hidden = run(
        &executor_config(index, ExecConfig::default().with_snapshot(snapshot)),
        &plan,
    );
    assert_eq!(visible.len(), 2);
    assert_eq!(hidden.len(), 1);
}

#[test]
fn key_range_helpers_tighten_bounds() {
    let range = KeyRange::unbounded()
        .with_lower(KeyBound::inclusive(Datum::Int4(1)))
        .with_upper(KeyBound::exclusive(Datum::Int4(5)));
    assert!(!range.is_unbounded());
    assert!(!range.is_empty());
    assert!(KeyRange::in_values(Vec::new()).is_empty());
    let mut bitmap = TidBitmap::new();
    bitmap.insert(Tid::new(2));
    assert!(bitmap.contains(Tid::new(2)));
    assert_eq!(bitmap.tids(), vec![Tid::new(2)]);
}
