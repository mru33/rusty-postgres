//! Push pipeline and external-sort tests, included by `executor.rs`.

use super::*;

fn push_rows(executor: &Executor, plan: &Plan) -> Vec<Vec<Datum>> {
    executor
        .execute_push(plan)
        .unwrap()
        .iter()
        .flat_map(Batch::rows)
        .collect()
}

fn assert_push_matches_pull(plan: &Plan) {
    let executor = executor();
    assert_eq!(run(&executor, plan), push_rows(&executor, plan));
}

#[test]
fn push_and_pull_agree_for_every_operator() {
    let plans = vec![
        scan(main_oid(), 1, &main_schema()),
        filter(
            scan(main_oid(), 1, &main_schema()),
            compare(OpKind::Eq, var(1, 2, "grp", OID_TEXT), text_const("a")),
            &main_schema(),
        ),
        project(
            scan(main_oid(), 1, &main_schema()),
            vec![target(
                1,
                "id",
                op(
                    OpKind::Add,
                    var(1, 1, "id", OID_INT4),
                    int4_const(1),
                    OID_INT4,
                ),
            )],
            vec![column("id", OID_INT4)],
        ),
        aggregate(
            scan(main_oid(), 1, &main_schema()),
            vec![var(1, 2, "grp", OID_TEXT)],
            vec![agg("count", Vec::new(), false, None, true, OID_INT8)],
            vec![column("grp", OID_TEXT), column("count", OID_INT8)],
        ),
        aggregate(
            scan(main_oid(), 1, &main_schema()),
            vec![var(1, 2, "grp", OID_TEXT)],
            Vec::new(),
            vec![column("grp", OID_TEXT)],
        ),
        sort(
            scan(main_oid(), 1, &main_schema()),
            vec![sort_key(var(1, 1, "id", OID_INT4), false, true)],
            &main_schema(),
        ),
        limit(
            scan(main_oid(), 1, &main_schema()),
            Some(2),
            1,
            &main_schema(),
        ),
        hash_join(
            scan(right_oid(), 2, &right_schema()),
            scan(main_oid(), 1, &main_schema()),
            join_schema(),
            JoinType::Inner,
            join_pairs(),
            None,
        ),
        nested_loop(
            scan(main_oid(), 1, &main_schema()),
            scan(right_oid(), 2, &right_schema()),
            join_schema(),
            JoinType::Left,
            Some(compare(
                OpKind::Eq,
                var(1, 1, "id", OID_INT4),
                var(2, 1, "fk", OID_INT4),
            )),
        ),
        values(
            vec![vec![int4_const(1), text_const("x")]],
            vec![column("id", OID_INT4), column("grp", OID_TEXT)],
        ),
        Plan::Result(ResultPlan {
            one_row: true,
            filter: None,
            target_list: vec![target(1, "one", int4_const(1))],
            schema: vec![column("one", OID_INT4)],
            stats: stats(),
        }),
    ];
    for plan in plans {
        assert_push_matches_pull(&plan);
    }
}

#[test]
fn push_pipeline_runs_scan_filter_project_into_aggregate_sink() {
    let input = project(
        filter(
            scan(main_oid(), 1, &main_schema()),
            Expr::IsNull {
                expr: Box::new(var(1, 3, "value", OID_INT4)),
                negated: true,
            },
            &main_schema(),
        ),
        vec![
            target(1, "grp", var(1, 2, "grp", OID_TEXT)),
            target(2, "value", var(1, 3, "value", OID_INT4)),
        ],
        vec![column("grp", OID_TEXT), column("value", OID_INT4)],
    );
    let plan = aggregate(
        input,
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
    assert_push_matches_pull(&plan);
}

#[test]
fn push_insert_with_returning_matches_pull() {
    let plan = Plan::Insert(InsertPlan {
        relation_name: "t".into(),
        relation_oid: main_oid(),
        columns: main_schema(),
        source: Box::new(values(
            vec![vec![int4_const(9), text_const("z"), int4_const(90)]],
            main_schema(),
        )),
        returning: vec![
            target(1, "id", var(1, 1, "id", OID_INT4)),
            target(2, "value", var(1, 3, "value", OID_INT4)),
        ],
        stats: stats(),
    });
    let pull = run(&executor(), &plan);
    let push = push_rows(&executor(), &plan);
    assert_eq!(pull, push);
    assert_eq!(push, vec![vec![Datum::Int4(9), Datum::Int4(90)]]);
}

#[test]
fn push_delete_with_returning_matches_pull() {
    let plan = Plan::Delete(DeletePlan {
        relation_name: "t".into(),
        relation_oid: main_oid(),
        input: Box::new(scan_filtered(
            main_oid(),
            1,
            &main_schema(),
            compare(OpKind::Eq, var(1, 1, "id", OID_INT4), int4_const(2)),
        )),
        returning: vec![target(1, "id", var(1, 1, "id", OID_INT4))],
        stats: stats(),
    });
    let pull = run(&executor(), &plan);
    let push = push_rows(&executor(), &plan);
    assert_eq!(pull, push);
    assert_eq!(push, vec![vec![Datum::Int4(2)]]);
}

fn big_table() -> InMemoryTable {
    let rows: Vec<Vec<Datum>> = (0..400)
        .map(|index| {
            vec![
                Datum::Int4((index * 7) % 50),
                Datum::Text(format!("g{}", index % 5)),
                Datum::Int4(400 - index),
            ]
        })
        .collect();
    InMemoryTable::from_rows(main_schema(), rows).unwrap()
}

fn spill_executor(batch_size: usize, work_mem: Option<usize>) -> Executor {
    let mut executor = Executor::with_config(ExecConfig {
        batch_size,
        work_mem,
        ..ExecConfig::default()
    });
    executor.add_in_memory_table(main_oid(), big_table());
    executor
}

fn big_sort_plan() -> Plan {
    sort(
        scan(main_oid(), 1, &main_schema()),
        vec![
            sort_key(var(1, 2, "grp", OID_TEXT), true, false),
            sort_key(var(1, 1, "id", OID_INT4), false, true),
        ],
        &main_schema(),
    )
}

#[test]
fn spill_sort_matches_in_memory_sort() {
    let plan = big_sort_plan();
    let in_memory = run(&spill_executor(10, None), &plan);
    let spilled = run(&spill_executor(10, Some(2_000)), &plan);
    assert_eq!(in_memory.len(), 400);
    assert_eq!(in_memory, spilled);
}

#[test]
fn spill_sort_is_batch_size_invariant() {
    let plan = big_sort_plan();
    let row_mode = run(&spill_executor(1, Some(2_000)), &plan);
    let batched = run(&spill_executor(10, Some(2_000)), &plan);
    assert_eq!(row_mode, batched);
}

#[test]
fn spill_sort_with_many_runs_uses_multipass_merge() {
    let plan = big_sort_plan();
    let spilled = run(&spill_executor(1, Some(500)), &plan);
    let in_memory = run(&spill_executor(1, None), &plan);
    assert_eq!(spilled, in_memory);
}

#[test]
fn sort_batch_larger_than_work_mem_is_a_clean_error() {
    let plan = big_sort_plan();
    let error = spill_executor(1024, Some(2_000))
        .execute(&plan)
        .unwrap_err();
    assert!(matches!(error, ExecError::OutOfMemory { .. }));
}

#[test]
fn hash_aggregate_memory_limit_is_a_clean_error() {
    let mut executor = Executor::with_config(ExecConfig::default().with_work_mem(1));
    executor.add_in_memory_table(main_oid(), main_table());
    let plan = aggregate(
        scan(main_oid(), 1, &main_schema()),
        vec![var(1, 2, "grp", OID_TEXT)],
        vec![agg("count", Vec::new(), false, None, true, OID_INT8)],
        vec![column("grp", OID_TEXT), column("count", OID_INT8)],
    );
    assert!(matches!(
        plan_error(&executor, &plan),
        ExecError::OutOfMemory { .. }
    ));
}

#[test]
fn hash_join_memory_limit_is_a_clean_error() {
    let mut executor = Executor::with_config(ExecConfig::default().with_work_mem(1));
    executor.add_in_memory_table(main_oid(), big_table());
    executor.add_in_memory_table(right_oid(), right_table());
    let plan = hash_join(
        scan(main_oid(), 1, &main_schema()),
        scan(right_oid(), 2, &right_schema()),
        join_schema(),
        JoinType::Inner,
        vec![(var(2, 1, "fk", OID_INT4), var(1, 1, "id", OID_INT4))],
        None,
    );
    assert!(matches!(
        plan_error(&executor, &plan),
        ExecError::OutOfMemory { .. }
    ));
}
