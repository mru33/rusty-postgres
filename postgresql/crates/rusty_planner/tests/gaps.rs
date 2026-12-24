//! Planner coverage for CTE-bearing DML, ordered-set aggregates, recursive
//! union flags, JOIN USING star expansion, clause-specific aggregate/window
//! diagnostics, VALUES queries and window frame validation.

use rusty_catalog::{BOOTSTRAP_SUPERUSER, Catalog, Oid, PUBLIC_NAMESPACE, RelKind};
use rusty_planner::query::AggregateExpr;
use rusty_planner::{Plan, PlannerError, Query, analyze_statement, explain, plan_query};
use rusty_types::oid::{OID_BOOL, OID_FLOAT8, OID_INT2, OID_INT4, OID_NUMERIC, OID_TEXT};

fn add_table(catalog: &mut Catalog, name: &str, columns: &[(&str, u32)]) {
    let relation = catalog
        .create_relation(PUBLIC_NAMESPACE, name, RelKind::Table, BOOTSTRAP_SUPERUSER)
        .unwrap();
    for (index, (column, type_oid)) in columns.iter().enumerate() {
        catalog
            .add_attribute(
                relation,
                rusty_catalog::Attribute::new(*column, Oid::new(*type_oid), (index + 1) as i16)
                    .unwrap(),
            )
            .unwrap();
    }
}

fn test_catalog() -> Catalog {
    let mut catalog = Catalog::bootstrap().unwrap();
    add_table(
        &mut catalog,
        "users",
        &[("id", OID_INT4), ("name", OID_TEXT), ("active", OID_BOOL)],
    );
    add_table(
        &mut catalog,
        "orders",
        &[
            ("id", OID_INT4),
            ("user_id", OID_INT4),
            ("total", OID_NUMERIC),
        ],
    );
    add_table(
        &mut catalog,
        "items",
        &[("id", OID_INT4), ("order_id", OID_INT4), ("qty", OID_INT2)],
    );
    add_table(
        &mut catalog,
        "a",
        &[("y", OID_INT4), ("x", OID_INT4), ("a1", OID_TEXT)],
    );
    add_table(
        &mut catalog,
        "b",
        &[("x", OID_INT4), ("z", OID_INT4), ("b1", OID_TEXT)],
    );
    add_table(
        &mut catalog,
        "m1",
        &[
            ("p", OID_INT4),
            ("q", OID_INT4),
            ("x", OID_INT4),
            ("r", OID_INT4),
        ],
    );
    add_table(
        &mut catalog,
        "m2",
        &[
            ("s", OID_INT4),
            ("x", OID_INT4),
            ("q", OID_INT4),
            ("t", OID_INT4),
        ],
    );
    catalog
}

fn analyze(sql: &str) -> Query {
    let catalog = test_catalog();
    analyze_statement(&catalog, sql).expect("analysis should succeed")
}

fn plan(sql: &str) -> Plan {
    let catalog = test_catalog();
    let query = analyze_statement(&catalog, sql).expect("analysis should succeed");
    plan_query(&query, &catalog).expect("planning should succeed")
}

fn error(sql: &str) -> PlannerError {
    let catalog = test_catalog();
    analyze_statement(&catalog, sql).expect_err("analysis should fail")
}

fn message(error: &PlannerError) -> String {
    error
        .to_string()
        .split(" at character ")
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn find_node(plan: &Plan, predicate: impl Fn(&Plan) -> bool + Copy) -> Option<&Plan> {
    if predicate(plan) {
        return Some(plan);
    }
    plan.children()
        .iter()
        .find_map(|child| find_node(child, predicate))
}

fn count_nodes(plan: &Plan, name: &str) -> usize {
    let here = usize::from(plan.node_name() == name);
    here + plan
        .children()
        .iter()
        .map(|child| count_nodes(child, name))
        .sum::<usize>()
}

fn target_names(query: &rusty_planner::SelectQuery) -> Vec<&str> {
    query
        .target_list
        .iter()
        .map(|entry| entry.name.as_str())
        .collect()
}

fn aggregate_in(plan: &Plan, name: &str) -> AggregateExpr {
    let Plan::HashAggregate(aggregate) =
        find_node(plan, |node| matches!(node, Plan::HashAggregate(_))).expect("aggregate")
    else {
        unreachable!()
    };
    aggregate
        .aggregates
        .iter()
        .find_map(|expr| match expr {
            rusty_planner::Expr::Aggregate(aggregate) if aggregate.name == name => {
                Some(aggregate.clone())
            }
            _ => None,
        })
        .expect("aggregate expression")
}

// ---------------------------------------------------------------------------
// CTEs on INSERT/UPDATE/DELETE/MERGE
// ---------------------------------------------------------------------------

#[test]
fn insert_with_cte_select_is_analyzed_and_planned() {
    let query = analyze("WITH c AS (SELECT 1 AS id) INSERT INTO users (id) SELECT id FROM c");
    let Query::Insert(insert) = query else {
        panic!("expected INSERT");
    };
    assert_eq!(insert.ctes.len(), 1);
    assert_eq!(insert.ctes[0].name, "c");
    assert_eq!(insert.ctes[0].references, 1);
    let rusty_planner::InsertSource::Select(select) = &insert.source else {
        panic!("expected SELECT source");
    };
    assert!(select.rtable.iter().any(|rte| {
        rte.cte
            .as_ref()
            .is_some_and(|cte| cte.index == 0 && cte.name == "c")
    }));

    let plan = plan("WITH c AS (SELECT 1 AS id) INSERT INTO users (id) SELECT id FROM c");
    assert!(matches!(plan, Plan::Insert(_)));
}

#[test]
fn update_with_cte_from_is_analyzed_and_planned() {
    let query = analyze(
        "WITH c AS (SELECT 10 AS id) UPDATE users SET name = 'u' FROM c WHERE users.id = c.id",
    );
    let Query::Update(update) = query else {
        panic!("expected UPDATE");
    };
    assert_eq!(update.ctes.len(), 1);
    assert_eq!(update.rtable.len(), 2);
    assert!(update.rtable[1].cte.is_some());
    let plan = plan(
        "WITH c AS (SELECT 10 AS id) UPDATE users SET name = 'u' FROM c WHERE users.id = c.id",
    );
    assert!(matches!(plan, Plan::Update(_)));
}

#[test]
fn delete_with_cte_using_is_analyzed_and_planned() {
    let query =
        analyze("WITH c AS (SELECT 10 AS id) DELETE FROM users USING c WHERE users.id = c.id");
    let Query::Delete(delete) = query else {
        panic!("expected DELETE");
    };
    assert_eq!(delete.ctes.len(), 1);
    assert_eq!(delete.rtable.len(), 2);
    assert!(delete.rtable[1].cte.is_some());
    let plan = plan("WITH c AS (SELECT 10 AS id) DELETE FROM users USING c WHERE users.id = c.id");
    assert!(matches!(plan, Plan::Delete(_)));
}

#[test]
fn merge_with_cte_source_is_analyzed_and_planned() {
    let sql = "WITH s AS (SELECT id FROM orders) \
               MERGE INTO users u USING s ON u.id = s.id \
               WHEN MATCHED THEN UPDATE SET name = 'm'";
    let query = analyze(sql);
    let Query::Merge(merge) = query else {
        panic!("expected MERGE");
    };
    assert_eq!(merge.ctes.len(), 1);
    assert_eq!(merge.rtable.len(), 2);
    assert!(merge.rtable[1].cte.is_some());
    let plan = plan(sql);
    assert!(matches!(plan, Plan::Merge(_)));
}

#[test]
fn multiply_referenced_cte_on_dml_is_materialized() {
    let sql = "WITH c AS (SELECT 1 AS id) \
               UPDATE users SET name = 'u' FROM c c1, c c2 \
               WHERE users.id = c1.id AND users.id = c2.id";
    let query = analyze(sql);
    let Query::Update(update) = query else {
        panic!("expected UPDATE");
    };
    assert_eq!(update.ctes[0].references, 2);
    assert!(update.ctes[0].materialized);
    let plan = plan(sql);
    assert_eq!(count_nodes(&plan, "CTE Scan"), 2);
}

#[test]
fn explicit_materialized_cte_on_dml_is_honoured() {
    let sql = "WITH c AS MATERIALIZED (SELECT 1 AS id) \
               UPDATE users SET name = 'u' FROM c WHERE users.id = c.id";
    let plan = plan(sql);
    assert_eq!(count_nodes(&plan, "CTE Scan"), 1);
}

#[test]
fn duplicate_cte_names_on_dml_are_42712() {
    let err = error(
        "WITH c AS (SELECT 1 AS id), c AS (SELECT 2 AS id) \
         UPDATE users SET name = 'u' FROM c",
    );
    assert_eq!(err.code(), "42712");
    assert!(
        err.to_string()
            .starts_with("WITH query name \"c\" specified more than once")
    );
}

// ---------------------------------------------------------------------------
// Ordered-set aggregates
// ---------------------------------------------------------------------------

#[test]
fn ordered_set_aggregate_keeps_within_group_direction() {
    let query =
        analyze("SELECT percentile_cont(0.25) WITHIN GROUP (ORDER BY total DESC) FROM orders");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    let rusty_planner::Expr::Aggregate(aggregate) = &select.target_list[0].expr else {
        panic!("expected aggregate");
    };
    assert_eq!(aggregate.name, "percentile_cont");
    assert_eq!(aggregate.result_type, OID_FLOAT8);
    assert_eq!(aggregate.within_group.len(), 1);
    assert!(!aggregate.within_group[0].ascending);
    assert!(aggregate.within_group[0].nulls_first);
    // The executor's ordered-set state reads the aggregated value first and
    // the direct fraction second.
    assert_eq!(aggregate.args.len(), 2);
    assert!(matches!(
        &aggregate.args[0],
        rusty_planner::Expr::Var(var) if var.name == "total" && var.var_type == OID_NUMERIC
    ));
    assert!(matches!(
        &aggregate.args[1],
        rusty_planner::Expr::Const(constant)
            if constant.value == rusty_planner::ConstValue::Number("0.25".to_owned())
    ));
}

#[test]
fn ordered_set_aggregate_ascending_defaults_nulls_last() {
    let query = analyze("SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY id) FROM users");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    let rusty_planner::Expr::Aggregate(aggregate) = &select.target_list[0].expr else {
        panic!("expected aggregate");
    };
    assert_eq!(aggregate.result_type, OID_INT4);
    assert!(aggregate.within_group[0].ascending);
    assert!(!aggregate.within_group[0].nulls_first);
}

#[test]
fn ordered_set_aggregate_is_planned_as_an_aggregate() {
    let plan = plan("SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY id DESC) FROM users");
    let aggregate = aggregate_in(&plan, "percentile_cont");
    assert_eq!(aggregate.within_group.len(), 1);
    assert!(!aggregate.within_group[0].ascending);
}

#[test]
fn ordered_set_aggregate_is_rejected_in_where() {
    let err = error(
        "SELECT id FROM users \
         WHERE percentile_cont(0.5) WITHIN GROUP (ORDER BY id) > 0",
    );
    assert_eq!(err.code(), "42803");
    assert_eq!(
        message(&err),
        "aggregate functions are not allowed in WHERE"
    );
}

#[test]
fn ordered_set_aggregate_requires_within_group() {
    let err = error("SELECT percentile_cont(0.5) FROM users");
    assert_eq!(err.code(), "42883");
    assert_eq!(
        message(&err),
        "function percentile_cont(numeric) does not exist"
    );
    let err = error("SELECT percentile_cont(0.5, 1) FROM users");
    assert_eq!(err.code(), "42809");
    assert_eq!(
        message(&err),
        "WITHIN GROUP is required for ordered-set aggregate percentile_cont"
    );
}

#[test]
fn ordered_set_aggregate_rejects_over() {
    let err = error("SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY id) OVER () FROM users");
    assert_eq!(err.code(), "0A000");
    assert_eq!(
        message(&err),
        "OVER is not supported for ordered-set aggregate percentile_cont"
    );
}

#[test]
fn ordinary_aggregate_rejects_within_group() {
    let err = error("SELECT count(*) WITHIN GROUP (ORDER BY id) FROM users");
    assert_eq!(err.code(), "42809");
    assert_eq!(
        message(&err),
        "count is not an ordered-set aggregate, so it cannot have WITHIN GROUP"
    );
    let err = error("SELECT sum(id) WITHIN GROUP (ORDER BY id) FROM users");
    assert_eq!(err.code(), "42883");
    assert_eq!(
        message(&err),
        "function sum(integer, integer) does not exist"
    );
}

#[test]
fn ordered_set_aggregate_rejects_unsupported_within_group_type() {
    let err = error("SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY name) FROM users");
    assert_eq!(err.code(), "42883");
    assert_eq!(
        message(&err),
        "function percentile_cont(numeric, text) does not exist"
    );
}

// ---------------------------------------------------------------------------
// RecursiveUnionPlan UNION ALL flag
// ---------------------------------------------------------------------------

fn recursive_union(sql: &str) -> bool {
    let plan = plan(sql);
    let node =
        find_node(&plan, |node| matches!(node, Plan::RecursiveUnion(_))).expect("recursive union");
    let Plan::RecursiveUnion(union) = node else {
        unreachable!()
    };
    union.all
}

#[test]
fn recursive_union_records_union_all() {
    assert!(recursive_union(
        "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 3) \
         SELECT * FROM t"
    ));
    assert!(!recursive_union(
        "WITH RECURSIVE t(n) AS (SELECT 1 UNION SELECT n + 1 FROM t WHERE n < 3) \
         SELECT * FROM t"
    ));
}

// ---------------------------------------------------------------------------
// SELECT * after JOIN ... USING
// ---------------------------------------------------------------------------

#[test]
fn using_join_star_puts_merged_columns_first() {
    let cases = [
        (
            "SELECT * FROM a JOIN b USING (x)",
            vec!["x", "y", "a1", "z", "b1"],
        ),
        (
            "SELECT * FROM b JOIN a USING (x)",
            vec!["x", "z", "b1", "y", "a1"],
        ),
        (
            "SELECT * FROM a LEFT JOIN b USING (x)",
            vec!["x", "y", "a1", "z", "b1"],
        ),
        (
            "SELECT * FROM a RIGHT JOIN b USING (x)",
            vec!["x", "y", "a1", "z", "b1"],
        ),
        (
            "SELECT * FROM a FULL JOIN b USING (x)",
            vec!["x", "y", "a1", "z", "b1"],
        ),
        (
            "SELECT * FROM m1 JOIN m2 USING (x, q)",
            vec!["x", "q", "p", "r", "s", "t"],
        ),
        (
            "SELECT * FROM m1 JOIN m2 USING (q, x)",
            vec!["q", "x", "p", "r", "s", "t"],
        ),
    ];
    for (sql, expected) in cases {
        let query = analyze(sql);
        let Query::Select(select) = query else {
            panic!("expected SELECT");
        };
        assert_eq!(target_names(&select), expected, "{sql}");
        let plan = plan(sql);
        let names: Vec<&str> = plan
            .schema()
            .iter()
            .map(|column| column.name.as_str())
            .collect();
        assert_eq!(names, expected, "{sql}");
    }
}

#[test]
fn nested_using_join_star_keeps_merged_column_once() {
    let query = analyze(
        "SELECT * FROM m1 JOIN m2 USING (x) \
         JOIN (SELECT id AS x, name FROM users) u USING (x)",
    );
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    let names = target_names(&select);
    assert_eq!(names.first(), Some(&"x"));
    assert_eq!(
        names.iter().filter(|name| **name == "x").count(),
        1,
        "{names:?}"
    );
}

#[test]
fn qualified_star_keeps_its_own_columns_in_order_in_a_using_join() {
    let query = analyze("SELECT a.* FROM a JOIN b USING (x)");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(target_names(&select), ["y", "x", "a1"]);

    let query = analyze("SELECT b.* FROM a JOIN b USING (x)");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(target_names(&select), ["x", "z", "b1"]);
}

// ---------------------------------------------------------------------------
// Aggregate and window diagnostics
// ---------------------------------------------------------------------------

#[test]
fn aggregates_in_wrong_clauses_report_the_clause() {
    let cases = [
        (
            "SELECT count(*) FROM users WHERE count(*) > 1",
            "aggregate functions are not allowed in WHERE",
        ),
        (
            "SELECT count(*) FROM users JOIN orders ON count(*) > 1",
            "aggregate functions are not allowed in JOIN conditions",
        ),
        (
            "SELECT count(*) FROM users GROUP BY count(*)",
            "aggregate functions are not allowed in GROUP BY",
        ),
        (
            "UPDATE users SET name = count(*)",
            "aggregate functions are not allowed in UPDATE",
        ),
        (
            "INSERT INTO users VALUES (1, 'a', true), (count(*), 'a', true)",
            "aggregate functions are not allowed in VALUES",
        ),
        (
            "INSERT INTO users VALUES (1, 'a', true) RETURNING count(*)",
            "aggregate functions are not allowed in RETURNING",
        ),
        (
            "SELECT sum(id) FILTER (WHERE count(*) > 1) FROM users",
            "aggregate functions are not allowed in FILTER",
        ),
        (
            "MERGE INTO users u USING orders o ON u.id = o.user_id \
             WHEN MATCHED AND count(*) > 1 THEN DELETE",
            "aggregate functions are not allowed in MERGE WHEN conditions",
        ),
        (
            "MERGE INTO users u USING orders o ON count(*) > 1 \
             WHEN MATCHED THEN DELETE",
            "aggregate functions are not allowed in JOIN conditions",
        ),
    ];
    for (sql, expected) in cases {
        let err = error(sql);
        assert_eq!(err.code(), "42803", "{sql}");
        assert_eq!(message(&err), expected, "{sql}");
    }
}

#[test]
fn nested_aggregates_are_rejected_with_the_postgres_message() {
    for sql in [
        "SELECT sum(sum(id)) FROM users",
        "SELECT count(*) FROM users ORDER BY sum(count(*))",
    ] {
        let err = error(sql);
        assert_eq!(err.code(), "42803", "{sql}");
        assert!(
            err.to_string()
                .starts_with("aggregate function calls cannot be nested"),
            "{sql}: {err}"
        );
    }
}

#[test]
fn windows_in_wrong_clauses_report_the_clause() {
    let cases = [
        (
            "SELECT id FROM users WHERE row_number() OVER () > 1",
            "42P20",
            "window functions are not allowed in WHERE",
        ),
        (
            "SELECT count(*) FROM users HAVING row_number() OVER () > 1",
            "42P20",
            "window functions are not allowed in HAVING",
        ),
        (
            "SELECT id FROM users GROUP BY row_number() OVER ()",
            "42P20",
            "window functions are not allowed in GROUP BY",
        ),
        (
            "SELECT count(*) FROM users JOIN orders ON row_number() OVER () > 1",
            "42P20",
            "window functions are not allowed in JOIN conditions",
        ),
        (
            "UPDATE users SET name = row_number() OVER ()",
            "42P20",
            "window functions are not allowed in UPDATE",
        ),
        (
            "INSERT INTO users VALUES (1, 'a', true) RETURNING row_number() OVER ()",
            "42P20",
            "window functions are not allowed in RETURNING",
        ),
        (
            "SELECT sum(id) FILTER (WHERE row_number() OVER () > 1) FROM users",
            "42P20",
            "window functions are not allowed in FILTER",
        ),
        (
            "SELECT row_number() OVER (PARTITION BY row_number() OVER ()) FROM users",
            "42P20",
            "window functions are not allowed in window definitions",
        ),
        (
            "SELECT sum(id) OVER (ORDER BY row_number() OVER ()) FROM users",
            "42P20",
            "window functions are not allowed in window definitions",
        ),
        (
            "MERGE INTO users u USING orders o ON u.id = o.user_id \
             WHEN MATCHED AND row_number() OVER () > 1 THEN DELETE",
            "42P20",
            "window functions are not allowed in MERGE WHEN conditions",
        ),
        (
            "MERGE INTO users u USING orders o ON row_number() OVER () > 1 \
             WHEN MATCHED THEN DELETE",
            "42P20",
            "window functions are not allowed in JOIN conditions",
        ),
    ];
    for (sql, code, expected) in cases {
        let err = error(sql);
        assert_eq!(err.code(), code, "{sql}");
        assert_eq!(message(&err), expected, "{sql}");
    }
}

#[test]
fn nested_windows_and_windows_inside_aggregates_are_rejected() {
    let err = error("SELECT sum(id) OVER (ORDER BY row_number() OVER ()) FROM users");
    assert_eq!(err.code(), "42P20");
    assert_eq!(
        message(&err),
        "window functions are not allowed in window definitions"
    );

    let err = error("SELECT sum(row_number() OVER ()) OVER () FROM users");
    assert_eq!(err.code(), "42P20");
    assert_eq!(message(&err), "window function calls cannot be nested");

    let err = error("SELECT sum(row_number() OVER ()) FROM users");
    assert_eq!(err.code(), "42803");
    assert_eq!(
        message(&err),
        "aggregate function calls cannot contain window function calls"
    );
}

// ---------------------------------------------------------------------------
// VALUES in every position, scalar subqueries and grouping sets
// ---------------------------------------------------------------------------

#[test]
fn values_query_is_analyzed_and_planned() {
    let query = analyze("VALUES (1, 'a'), (2, 'b')");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(target_names(&select), ["column1", "column2"]);
    assert_eq!(select.target_list[0].type_oid(), OID_INT4);
    assert_eq!(select.target_list[1].type_oid(), OID_TEXT);
    assert_eq!(select.values.as_ref().map(Vec::len), Some(2));
    assert_eq!(select.values.as_ref().unwrap()[0].len(), 2);

    let plan = plan("VALUES (1, 'a'), (2, 'b')");
    assert!(matches!(plan, Plan::Values(_)));
    assert!(explain(&plan).contains("Values Scan on \"*VALUES*\""));
}

#[test]
fn values_type_is_promoted_across_rows() {
    let query = analyze("VALUES (1), (2.5)");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.target_list[0].type_oid(), OID_NUMERIC);
    let query = analyze("VALUES (NULL)");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.target_list[0].type_oid(), OID_TEXT);
}

#[test]
fn values_is_analyzed_in_all_positions() {
    // FROM subquery, including a column alias list.
    let query = analyze("SELECT * FROM (VALUES (1, 'a'), (2, 'b')) AS v");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(target_names(&select), ["column1", "column2"]);
    assert!(
        select.rtable[0]
            .subquery
            .as_ref()
            .is_some_and(|sub| sub.values.is_some())
    );

    let query = analyze("SELECT a, b FROM (VALUES (1, 2)) AS v(a, b)");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(target_names(&select), ["a", "b"]);
    let planned = plan("SELECT a, b FROM (VALUES (1, 2)) AS v(a, b) WHERE a = 1");
    assert!(find_node(&planned, |node| matches!(node, Plan::SubqueryScan(_))).is_some());

    // CTE body.
    let query = analyze("WITH v AS (VALUES (1, 'a')) SELECT * FROM v");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(target_names(&select), ["column1", "column2"]);
    let planned = plan("WITH v AS (VALUES (1, 'a')) SELECT * FROM v");
    assert!(find_node(&planned, |node| matches!(node, Plan::Values(_))).is_some());

    // Set-operation branch.
    let query = analyze("SELECT 1 UNION ALL VALUES (2), (3)");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert!(select.set_op.is_some());
    let planned = plan("SELECT 1 UNION ALL VALUES (2), (3)");
    assert!(find_node(&planned, |node| matches!(node, Plan::Values(_))).is_some());

    // Scalar subquery.
    let query = analyze("SELECT (VALUES (42))");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(target_names(&select), ["column1"]);
    assert!(matches!(
        select.target_list[0].expr,
        rusty_planner::Expr::ScalarSubquery(_)
    ));
    let planned = plan("SELECT (VALUES (42))");
    assert!(matches!(planned, Plan::InitPlan(_)));
    assert!(find_node(&planned, |node| matches!(node, Plan::Values(_))).is_some());

    // ORDER BY / LIMIT directly on VALUES.
    let planned = plan("VALUES (1), (3), (2) ORDER BY 1 DESC LIMIT 1");
    assert!(matches!(planned, Plan::Limit(_)));
    assert!(find_node(&planned, |node| matches!(node, Plan::Sort(_))).is_some());
    let query = analyze("VALUES (1), (3), (2) ORDER BY 1 DESC LIMIT 1");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.sort_clause.len(), 1);
    assert!(!select.sort_clause[0].ascending);
    assert_eq!(select.limit, Some(1));
}

#[test]
fn values_errors_match_postgres() {
    let err = error("VALUES (1, 2), (3)");
    assert_eq!(err.code(), "42601");
    assert_eq!(message(&err), "VALUES lists must all be the same length");

    let err = error("VALUES (1), (true)");
    assert_eq!(err.code(), "42804");
    assert_eq!(
        message(&err),
        "VALUES types integer and boolean cannot be matched"
    );

    let err = error("SELECT (VALUES (1, 2))");
    assert_eq!(err.code(), "42601");
    assert_eq!(message(&err), "subquery must return only one column");
}

#[test]
fn subqueries_in_the_select_list_are_planned() {
    let query = analyze("SELECT (SELECT max(id) FROM users), id FROM users");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(target_names(&select), ["max", "id"]);
    let planned = plan("SELECT (SELECT max(id) FROM users), id FROM users");
    assert_eq!(count_nodes(&planned, "InitPlan"), 1);

    let query = analyze("SELECT (SELECT 1), (SELECT 2), (SELECT 3)");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(target_names(&select), ["?column?", "?column?", "?column?"]);
    let planned = plan("SELECT (SELECT 1), (SELECT 2), (SELECT 3)");
    assert_eq!(count_nodes(&planned, "InitPlan"), 3);

    let planned = plan(
        "SELECT u.id, (SELECT max(o.total) FROM orders o WHERE o.user_id = u.id) FROM users u",
    );
    assert_eq!(count_nodes(&planned, "SubPlan"), 1);

    let query = analyze("SELECT (SELECT 1 AS one)");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(target_names(&select), ["one"]);
}

#[test]
fn lateral_subqueries_are_analyzed_and_planned() {
    let planned = plan("SELECT * FROM users u, LATERAL (SELECT 1 AS x) s");
    assert!(find_node(&planned, |node| matches!(node, Plan::SubqueryScan(_))).is_some());

    let planned = plan(
        "SELECT u.id, s.z FROM users u, LATERAL (SELECT o.total AS z FROM orders o WHERE o.user_id = u.id) s",
    );
    let scan = find_node(&planned, |node| matches!(node, Plan::SubqueryScan(_)))
        .expect("lateral subquery scan");
    let Plan::SubqueryScan(scan) = scan else {
        unreachable!()
    };
    assert!(scan.correlated);
    assert_eq!(scan.params.len(), 1);
    assert_eq!(scan.params[0].name, "id");
    assert!(matches!(planned, Plan::Project(_)));
}

#[test]
fn grouping_sets_rollup_cube_cover_expected_sets() {
    let query = analyze("SELECT id, count(*) FROM users GROUP BY GROUPING SETS ((id), ())");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.grouping_sets.len(), 2);
    assert_eq!(select.grouping_sets[0].len(), 1);
    assert!(select.grouping_sets[1].is_empty());

    let query = analyze("SELECT id, count(*) FROM users GROUP BY ROLLUP (id)");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.grouping_sets.len(), 2);

    let query = analyze("SELECT id, count(*) FROM users GROUP BY CUBE (id)");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.grouping_sets.len(), 2);

    // Combining a plain GROUP BY item with ROLLUP keeps the plain item in
    // every set.
    let query = analyze("SELECT active, id, count(*) FROM users GROUP BY active, ROLLUP (id)");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.grouping_sets.len(), 2);
    assert!(select.grouping_sets.iter().all(|set| set.len() >= 1));
    assert!(select.grouping_sets.iter().any(|set| set.len() == 2));
}

// ---------------------------------------------------------------------------
// Window frame validation
// ---------------------------------------------------------------------------

#[test]
fn window_frame_bound_errors_match_postgres() {
    let cases = [
        (
            "SELECT sum(id) OVER (ORDER BY id RANGE BETWEEN UNBOUNDED FOLLOWING AND CURRENT ROW) FROM users",
            "frame start cannot be UNBOUNDED FOLLOWING",
        ),
        (
            "SELECT sum(id) OVER (ORDER BY id RANGE BETWEEN CURRENT ROW AND UNBOUNDED PRECEDING) FROM users",
            "frame end cannot be UNBOUNDED PRECEDING",
        ),
        (
            "SELECT sum(id) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND CURRENT ROW) FROM users",
            "frame starting from following row cannot have preceding rows",
        ),
        (
            "SELECT sum(id) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 1 PRECEDING) FROM users",
            "frame starting from following row cannot have preceding rows",
        ),
        (
            "SELECT sum(id) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND 1 PRECEDING) FROM users",
            "frame starting from current row cannot have preceding rows",
        ),
        (
            "SELECT sum(id) OVER (GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM users",
            "GROUPS mode requires an ORDER BY clause",
        ),
        (
            "SELECT sum(id) OVER (RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM users",
            "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column",
        ),
        (
            "SELECT sum(id) OVER (ORDER BY id, name RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM users",
            "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column",
        ),
    ];
    for (sql, expected) in cases {
        let err = error(sql);
        assert_eq!(err.code(), "42P20", "{sql}");
        assert_eq!(message(&err), expected, "{sql}");
    }
}

#[test]
fn window_frame_offset_variables_and_range_types_are_rejected() {
    let err = error(
        "SELECT sum(id) OVER (ORDER BY id ROWS BETWEEN id PRECEDING AND CURRENT ROW) FROM users",
    );
    assert_eq!(err.code(), "42P10");
    assert_eq!(message(&err), "argument of ROWS must not contain variables");

    let err = error(
        "SELECT sum(name) OVER (ORDER BY name RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM users",
    );
    assert_eq!(err.code(), "0A000");
    assert_eq!(
        message(&err),
        "RANGE with offset PRECEDING/FOLLOWING is not supported for column type text"
    );

    let err = error(
        "SELECT sum(id) OVER (ORDER BY id RANGE BETWEEN 1.5 PRECEDING AND CURRENT ROW) FROM users",
    );
    assert_eq!(err.code(), "0A000");
    assert_eq!(
        message(&err),
        "RANGE with offset PRECEDING/FOLLOWING is not supported for column type integer and offset type numeric"
    );
}
