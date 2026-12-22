//! End-to-end planner tests: analysis, planning and `EXPLAIN` rendering.

use rusty_catalog::{BOOTSTRAP_SUPERUSER, Catalog, Oid, PUBLIC_NAMESPACE, RelKind};
use rusty_planner::{Plan, PlannerError, Query, analyze_statement, explain, plan_query};
use rusty_types::oid::{OID_BOOL, OID_INT2, OID_INT4, OID_NUMERIC, OID_TEXT};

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
    add_table(&mut catalog, "small", &[("id", OID_INT4)]);
    add_table(
        &mut catalog,
        "large",
        &[("id", OID_INT4), ("payload", OID_TEXT)],
    );
    for name in ["a", "b", "c", "d", "e"] {
        add_table(&mut catalog, name, &[("id", OID_INT4)]);
    }
    catalog
}

fn analyze(sql: &str) -> Result<Query, PlannerError> {
    let catalog = test_catalog();
    analyze_statement(&catalog, sql)
}

fn plan(sql: &str) -> Plan {
    let catalog = test_catalog();
    let query = analyze_statement(&catalog, sql).expect("analysis should succeed");
    plan_query(&query, &catalog).expect("planning should succeed")
}

fn error(sql: &str) -> PlannerError {
    analyze(sql).expect_err("analysis should fail")
}

fn count_joins(plan: &Plan) -> usize {
    let mut count = match plan {
        Plan::HashJoin(_) | Plan::NestedLoopJoin(_) => 1,
        _ => 0,
    };
    for child in plan.children() {
        count += count_joins(child);
    }
    count
}

fn hash_joins_balanced(plan: &Plan) -> bool {
    if let Plan::HashJoin(join) = plan {
        if join.build.rows() > join.probe.rows() + 1e-9 {
            return false;
        }
    }
    plan.children()
        .iter()
        .all(|child| hash_joins_balanced(child))
}

// ---------------------------------------------------------------------------
// Analysis
// ---------------------------------------------------------------------------

#[test]
fn analyze_simple_select() {
    let query = analyze("SELECT id, name FROM users").unwrap();
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.rtable.len(), 1);
    assert_eq!(select.target_list.len(), 2);
    assert_eq!(select.target_list[0].name, "id");
    assert_eq!(select.target_list[1].type_oid(), OID_TEXT);
}

#[test]
fn analyze_complex_select() {
    let query = analyze(
        "SELECT u.id, count(*) AS n FROM users u \
         WHERE u.active GROUP BY u.id HAVING count(*) > 1 \
         ORDER BY n DESC LIMIT 10 OFFSET 5",
    )
    .unwrap();
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.group_by.len(), 1);
    assert!(select.having.is_some());
    assert_eq!(select.sort_clause.len(), 1);
    assert_eq!(select.limit, Some(10));
    assert_eq!(select.offset, Some(5));
}

#[test]
fn analyze_inner_join() {
    let query =
        analyze("SELECT u.name, o.total FROM users u JOIN orders o ON u.id = o.user_id").unwrap();
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.rtable.len(), 2);
    assert_eq!(select.target_list.len(), 2);
}

#[test]
fn analyze_left_join() {
    let query = analyze("SELECT * FROM users u LEFT JOIN orders o ON u.id = o.user_id").unwrap();
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.rtable.len(), 2);
    // users(3) + orders(3)
    assert_eq!(select.target_list.len(), 6);
}

#[test]
fn analyze_cross_join() {
    let query = analyze("SELECT * FROM users, orders").unwrap();
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.rtable.len(), 2);
    assert_eq!(select.target_list.len(), 6);
}

#[test]
fn analyze_aggregate_count_star() {
    let query = analyze("SELECT count(*) FROM users").unwrap();
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert!(select.target_list[0].expr.contains_aggregate());
    assert_eq!(select.target_list[0].name, "count");
}

#[test]
fn analyze_group_by_ordinal() {
    let query = analyze("SELECT active, count(*) FROM users GROUP BY 1").unwrap();
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.group_by.len(), 1);
    assert_eq!(select.group_by[0], select.target_list[0].expr);
}

#[test]
fn analyze_order_by_ordinal() {
    let query = analyze("SELECT id FROM users ORDER BY 1").unwrap();
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.sort_clause.len(), 1);
    assert!(select.sort_clause[0].ascending);
}

#[test]
fn analyze_star_expands_every_relation() {
    let query = analyze("SELECT * FROM users u, orders o").unwrap();
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.target_list.len(), 6);
}

#[test]
fn analyze_qualified_star() {
    let query = analyze("SELECT o.* FROM users u, orders o").unwrap();
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.target_list.len(), 3);
    assert!(select.target_list.iter().all(|entry| entry.name != "name"));
}

#[test]
fn analyze_alias_column_list() {
    let query = analyze("SELECT uid, uname FROM users u(uid, uname, uactive)").unwrap();
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.target_list[0].name, "uid");
    assert_eq!(select.target_list[1].name, "uname");
}

#[test]
fn analyze_using_join_hides_the_duplicate_column() {
    let query = analyze("SELECT * FROM users u JOIN orders o USING (id)").unwrap();
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    // users(id,name,active) + orders(id hidden,user_id,total)
    assert_eq!(select.target_list.len(), 5);
    let names: Vec<&str> = select
        .target_list
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, ["id", "name", "active", "user_id", "total"]);
}

#[test]
fn error_undefined_table() {
    assert_eq!(error("SELECT * FROM missing").code(), "42P01");
}

#[test]
fn error_undefined_column() {
    assert_eq!(error("SELECT missing FROM users").code(), "42703");
}

#[test]
fn error_ambiguous_column() {
    assert_eq!(error("SELECT id FROM users, orders").code(), "42702");
}

#[test]
fn error_ambiguous_alias() {
    assert_eq!(error("SELECT * FROM users u, orders u").code(), "42P09");
}

#[test]
fn error_type_mismatch() {
    let err = error("SELECT * FROM users WHERE id = true");
    assert_eq!(err.code(), "42804");
}

#[test]
fn error_where_is_not_boolean() {
    assert_eq!(error("SELECT * FROM users WHERE id").code(), "42804");
}

#[test]
fn error_subquery_in_from() {
    let err = error("SELECT * FROM (SELECT 1) s");
    assert_eq!(err.code(), "0A000");
    assert!(err.to_string().contains("subquer"));
}

#[test]
fn error_scalar_subquery() {
    assert_eq!(error("SELECT (SELECT 1)").code(), "0A000");
}

#[test]
fn error_exists_subquery() {
    assert_eq!(error("SELECT EXISTS (SELECT 1)").code(), "0A000");
}

#[test]
fn error_in_subquery() {
    assert_eq!(
        error("SELECT id FROM users WHERE id IN (SELECT id FROM orders)").code(),
        "0A000"
    );
}

#[test]
fn error_order_by_bad_position() {
    let err = error("SELECT id FROM users ORDER BY 3");
    assert_eq!(err.code(), "42P10");
}

#[test]
fn error_group_by_bad_position() {
    let err = error("SELECT id FROM users GROUP BY 3");
    assert_eq!(err.code(), "42P10");
}

#[test]
fn error_ungrouped_column() {
    let err = error("SELECT id, count(*) FROM users");
    assert_eq!(err.code(), "42803");
    assert!(err.to_string().contains("GROUP BY"));
}

#[test]
fn error_order_by_unknown_alias() {
    assert_eq!(error("SELECT id FROM users ORDER BY nope").code(), "42703");
}

#[test]
fn error_too_many_column_aliases() {
    assert_eq!(error("SELECT * FROM users u(a, b)").code(), "42P10");
}

#[test]
fn error_insert_duplicate_column() {
    assert_eq!(
        error("INSERT INTO users (id, id) VALUES (1, 2)").code(),
        "42701"
    );
}

#[test]
fn error_insert_arity() {
    assert_eq!(error("INSERT INTO users VALUES (1)").code(), "42601");
}

#[test]
fn error_insert_type_mismatch() {
    assert_eq!(
        error("INSERT INTO users VALUES (true, 'a', true)").code(),
        "42804"
    );
}

#[test]
fn error_view_needs_rewriting() {
    let mut catalog = test_catalog();
    catalog
        .create_relation(PUBLIC_NAMESPACE, "v", RelKind::View, BOOTSTRAP_SUPERUSER)
        .unwrap();
    let err = analyze_statement(&catalog, "SELECT * FROM v").unwrap_err();
    assert_eq!(err.code(), "0A000");
    assert!(err.to_string().contains("view"));
}

#[test]
fn analyze_insert_values_and_returning() {
    let query = analyze("INSERT INTO users VALUES (1, 'a', true) RETURNING id").unwrap();
    let Query::Insert(insert) = query else {
        panic!("expected INSERT");
    };
    assert_eq!(insert.columns.len(), 3);
    assert_eq!(insert.returning.len(), 1);
}

#[test]
fn analyze_insert_select() {
    let query = analyze("INSERT INTO users SELECT id, name, true FROM users").unwrap();
    let Query::Insert(insert) = query else {
        panic!("expected INSERT");
    };
    assert!(matches!(
        insert.source,
        rusty_planner::InsertSource::Select(_)
    ));
}

#[test]
fn analyze_update_with_from() {
    let query =
        analyze("UPDATE users SET name = 'x' FROM orders o WHERE users.id = o.user_id").unwrap();
    let Query::Update(update) = query else {
        panic!("expected UPDATE");
    };
    assert_eq!(update.rtable.len(), 2);
    assert_eq!(update.assignments.len(), 1);
}

#[test]
fn analyze_delete_using() {
    let query = analyze("DELETE FROM users USING orders WHERE users.id = orders.user_id").unwrap();
    let Query::Delete(delete) = query else {
        panic!("expected DELETE");
    };
    assert_eq!(delete.rtable.len(), 2);
    assert!(delete.where_clause.is_some());
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

#[test]
fn plan_is_project_over_seq_scan() {
    let plan = plan("SELECT id FROM users");
    let Plan::Project(project) = &plan else {
        panic!("expected Project, got {}", plan.node_name());
    };
    assert!(matches!(*project.input, Plan::SeqScan(_)));
}

#[test]
fn filter_is_pushed_into_the_scan() {
    let plan = plan("SELECT * FROM users WHERE id = 1");
    let Plan::Project(project) = &plan else {
        panic!("expected Project");
    };
    let Plan::SeqScan(scan) = project.input.as_ref() else {
        panic!("expected SeqScan, got {}", project.input.node_name());
    };
    assert!(scan.filter.is_some());
    assert!(scan.stats.rows < 1000.0);
}

#[test]
fn join_predicates_become_hash_conditions() {
    let plan = plan("SELECT * FROM users u JOIN orders o ON u.id = o.user_id WHERE u.id = o.id");
    let mut found = false;
    fn walk(plan: &Plan, found: &mut bool) {
        if let Plan::HashJoin(join) = plan {
            if !join.hash_condition.is_empty() {
                *found = true;
            }
        }
        for child in plan.children() {
            walk(child, found);
        }
    }
    walk(&plan, &mut found);
    assert!(found);
}

#[test]
fn hash_join_builds_the_smaller_side() {
    let plan = plan("SELECT * FROM users u JOIN orders o ON u.id = o.user_id WHERE u.id = 1");
    assert!(
        hash_joins_balanced(&plan),
        "build side must be the smaller one"
    );
}

#[test]
fn four_relation_join_uses_dp_and_balanced_hash_builds() {
    let plan = plan(
        "SELECT * FROM a, b, c, d \
         WHERE a.id = b.id AND b.id = c.id AND c.id = d.id AND a.id > 0",
    );
    assert_eq!(count_joins(&plan), 3);
    assert!(hash_joins_balanced(&plan));
}

#[test]
fn five_relation_join_falls_back_to_greedy() {
    let plan = plan(
        "SELECT * FROM a, b, c, d, e \
         WHERE a.id = b.id AND b.id = c.id AND c.id = d.id AND d.id = e.id",
    );
    assert_eq!(count_joins(&plan), 4);
    assert!(hash_joins_balanced(&plan));
}

#[test]
fn sort_and_limit_are_stacked() {
    let plan = plan("SELECT id FROM users ORDER BY id DESC LIMIT 5");
    let Plan::Limit(limit) = &plan else {
        panic!("expected Limit, got {}", plan.node_name());
    };
    assert_eq!(limit.limit, Some(5));
    assert!(matches!(*limit.input, Plan::Sort(_)));
}

#[test]
fn aggregate_plan_has_hash_aggregate() {
    let plan = plan("SELECT active, count(*) FROM users GROUP BY active");
    let Plan::Project(project) = &plan else {
        panic!("expected Project");
    };
    assert!(matches!(*project.input, Plan::HashAggregate(_)));
}

#[test]
fn distinct_plan_has_hash_aggregate() {
    let plan = plan("SELECT DISTINCT active FROM users");
    let Plan::Project(project) = &plan else {
        panic!("expected Project");
    };
    assert!(matches!(*project.input, Plan::HashAggregate(_)));
}

#[test]
fn select_without_from_is_a_result() {
    let plan = plan("SELECT 1");
    let Plan::Project(project) = &plan else {
        panic!("expected Project");
    };
    assert!(matches!(*project.input, Plan::Result(_)));
}

#[test]
fn insert_plan_has_values_source() {
    let plan = plan("INSERT INTO users VALUES (1, 'a', true)");
    let Plan::Insert(insert) = &plan else {
        panic!("expected Insert");
    };
    assert!(matches!(*insert.source, Plan::Values(_)));
}

#[test]
fn left_join_never_shrinks_below_the_preserved_side() {
    let plan = plan("SELECT * FROM users u LEFT JOIN orders o ON u.id = o.user_id");
    let users_rows = 1000.0;
    assert!(plan.rows() >= users_rows);
}

#[test]
fn sort_costs_more_than_no_sort() {
    let unsorted = plan("SELECT id FROM users");
    let sorted = plan("SELECT id FROM users ORDER BY id");
    assert!(sorted.total_cost() >= unsorted.total_cost());
}

#[test]
fn filtered_plan_has_fewer_rows() {
    let unfiltered = plan("SELECT * FROM users");
    let filtered = plan("SELECT * FROM users WHERE id = 1");
    assert!(filtered.rows() < unfiltered.rows());
}

#[test]
fn explain_golden_simple() {
    let plan = plan("SELECT id FROM users WHERE id = 1");
    let expected = "\
Project  (cost=10.00..20.06 rows=5 width=4)
  Output: users.id
  ->  Seq Scan on users  (cost=10.00..20.01 rows=5 width=61)
        Filter: (users.id = 1)
";
    assert_eq!(explain(&plan), expected);
}

#[test]
fn explain_renders_hash_join_with_hash_child() {
    let plan = plan("SELECT * FROM users u JOIN orders o ON u.id = o.user_id");
    let text = explain(&plan);
    assert!(text.contains("Hash Join"));
    assert!(text.contains("Hash Cond:"));
    assert!(text.contains("Hash  (cost="));
    assert!(text.contains("Seq Scan on users u"));
    assert!(text.contains("Seq Scan on orders o"));
}

#[test]
fn explain_renders_data_modifying_nodes() {
    let insert = explain(&plan("INSERT INTO users VALUES (1, 'a', true)"));
    assert!(insert.starts_with("Insert on users"));
    assert!(insert.contains("Values Scan on \"*VALUES*\""));

    let update = explain(&plan("UPDATE users SET name = 'x' WHERE id = 1"));
    assert!(update.starts_with("Update on users"));
    assert!(update.contains("Set: name ="));

    let delete = explain(&plan("DELETE FROM users WHERE id = 1"));
    assert!(delete.starts_with("Delete on users"));
    assert!(delete.contains("Seq Scan on users"));
}

#[test]
fn every_plan_node_reports_a_schema_and_cost() {
    for sql in [
        "SELECT * FROM users",
        "SELECT id FROM users WHERE id = 1",
        "SELECT active, count(*) FROM users GROUP BY active",
        "SELECT id FROM users ORDER BY id LIMIT 3",
        "SELECT * FROM users u JOIN orders o ON u.id = o.user_id",
        "INSERT INTO users VALUES (1, 'a', true)",
        "UPDATE users SET name = 'x'",
        "DELETE FROM users",
    ] {
        let plan = plan(sql);
        assert!(plan.total_cost() >= plan.startup_cost(), "costs for {sql}");
        assert!(plan.rows() >= 0.0, "rows for {sql}");
        assert!(plan.width() > 0, "width for {sql}");
    }
}

#[test]
fn explain_golden_hash_join() {
    let plan =
        plan("SELECT u.name FROM users u JOIN orders o ON u.id = o.user_id WHERE o.total > 10");
    let expected = "\
Project  (cost=31.67..53.33 rows=333 width=32)
  Output: u.name
  ->  Hash Join  (cost=31.67..50.00 rows=333 width=61)
        Hash Cond: (u.id = o.user_id)
        ->  Seq Scan on users u  (cost=10.00..22.50 rows=1000 width=61)
        ->  Hash  (cost=10.00..20.83 rows=333 width=48)
              ->  Seq Scan on orders o  (cost=10.00..20.83 rows=333 width=48)
                    Filter: (o.total > (10)::numeric)
";
    assert_eq!(explain(&plan), expected);
}
