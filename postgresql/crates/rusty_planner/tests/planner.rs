//! End-to-end planner tests: analysis, planning and `EXPLAIN` rendering.

use rusty_catalog::{BOOTSTRAP_SUPERUSER, Catalog, IndexEntry, Oid, PUBLIC_NAMESPACE, RelKind};
use rusty_planner::{
    Cost, CostModel, GroupingPlan, IndexDescriptor, IndexRegistry, JoinType, Plan, Planner,
    PlannerError, Query, SetOpStrategy, analyze_statement, explain, plan_query,
};
use rusty_types::oid::{
    OID_BIT, OID_BOOL, OID_BYTEA, OID_DATE, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8,
    OID_INTERVAL, OID_NUMERIC, OID_TEXT, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ,
};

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

fn plan_contains(plan: &Plan, predicate: impl Fn(&Plan) -> bool + Copy) -> bool {
    if predicate(plan) {
        return true;
    }
    plan.children()
        .iter()
        .any(|child| plan_contains(child, predicate))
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
fn error_duplicate_alias() {
    let err = error("SELECT * FROM users u, orders u");
    assert_eq!(err.code(), "42712");
    assert!(
        err.to_string()
            .starts_with("table name \"u\" specified more than once")
    );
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
fn subquery_in_from_is_planned() {
    let plan = plan("SELECT * FROM (SELECT 1 AS x) s");
    assert!(matches!(plan, Plan::Project(_)));
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::SubqueryScan(_)
    )));
}

#[test]
fn scalar_subquery_makes_an_init_plan() {
    let plan = plan("SELECT (SELECT 1)");
    let Plan::InitPlan(init) = &plan else {
        panic!("expected InitPlan, got {}", plan.node_name());
    };
    assert!(matches!(*init.parent, Plan::Project(_)));
}

#[test]
fn exists_subquery_makes_an_init_plan() {
    let plan = plan("SELECT EXISTS (SELECT 1)");
    assert!(matches!(plan, Plan::InitPlan(_)));
}

#[test]
fn in_subquery_becomes_a_semi_join() {
    let plan = plan("SELECT id FROM users WHERE id IN (SELECT id FROM orders)");
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::HashJoin(join) if join.join_type == rusty_planner::JoinType::Semi
    )));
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
    assert_eq!(
        error("INSERT INTO users (id, name) VALUES (1)").code(),
        "42601"
    );
}

#[test]
fn short_values_row_without_column_list_is_defaulted() {
    let query = analyze("INSERT INTO users VALUES (1)").unwrap();
    let Query::Insert(insert) = query else {
        panic!("expected INSERT");
    };
    let rusty_planner::InsertSource::Values(rows) = insert.source else {
        panic!("expected VALUES");
    };
    assert_eq!(rows[0].len(), 3);
    // Missing trailing values become typed NULLs (no catalog default exists).
    assert!(matches!(rows[0][2], rusty_planner::Expr::Const(_)));
    assert_eq!(rows[0][2].expr_type(), OID_BOOL);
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

// ---------------------------------------------------------------------------
// Index paths
// ---------------------------------------------------------------------------

fn plan_indexed(
    sql: &str,
    columns: &[i16],
    correlation: f64,
    configure: impl Fn(&mut CostModel),
) -> Plan {
    plan_indexed_custom(
        sql,
        |entry| entry.with_columns(columns.to_vec()),
        correlation,
        configure,
    )
}

fn plan_indexed_custom(
    sql: &str,
    build_index: impl FnOnce(IndexEntry) -> IndexEntry,
    correlation: f64,
    configure: impl Fn(&mut CostModel),
) -> Plan {
    let mut catalog = test_catalog();
    let relation = catalog.relation("users").unwrap().oid;
    let index_oid = catalog.allocate_oid().unwrap();
    let entry = build_index(
        IndexEntry::new(
            index_oid,
            "users_idx",
            PUBLIC_NAMESPACE,
            relation,
            Oid::INVALID,
        )
        .unwrap(),
    );
    catalog.add_index(entry).unwrap();
    let descriptor =
        IndexDescriptor::from_entry(&catalog, catalog.index_by_oid(index_oid).unwrap())
            .unwrap()
            .with_correlation(correlation);
    let mut registry = IndexRegistry::new();
    registry.add(descriptor);
    let mut model = CostModel::new();
    configure(&mut model);
    let query = analyze_statement(&catalog, sql).unwrap();
    Planner::with_indexes_and_cost_model(&catalog, &registry, model)
        .plan(&query)
        .unwrap()
}

fn plan_indexed_visibility(
    sql: &str,
    columns: &[i16],
    correlation: f64,
    all_visible_fraction: f64,
) -> Plan {
    let mut catalog = test_catalog();
    let relation = catalog.relation("users").unwrap().oid;
    let index_oid = catalog.allocate_oid().unwrap();
    let entry = IndexEntry::new(
        index_oid,
        "users_idx",
        PUBLIC_NAMESPACE,
        relation,
        Oid::INVALID,
    )
    .unwrap()
    .with_columns(columns.to_vec());
    catalog.add_index(entry).unwrap();
    let descriptor =
        IndexDescriptor::from_entry(&catalog, catalog.index_by_oid(index_oid).unwrap())
            .unwrap()
            .with_correlation(correlation)
            .with_all_visible_fraction(all_visible_fraction);
    let mut registry = IndexRegistry::new();
    registry.add(descriptor);
    let query = analyze_statement(&catalog, sql).unwrap();
    Planner::with_indexes(&catalog, &registry)
        .plan(&query)
        .unwrap()
}

fn plan_indexed_stats(
    sql: &str,
    columns: &[i16],
    correlation: f64,
    pages: f64,
    tuples: f64,
) -> Plan {
    let mut catalog = test_catalog();
    let relation = catalog.relation("users").unwrap().oid;
    let index_oid = catalog.allocate_oid().unwrap();
    let entry = IndexEntry::new(
        index_oid,
        "users_idx",
        PUBLIC_NAMESPACE,
        relation,
        Oid::INVALID,
    )
    .unwrap()
    .with_columns(columns.to_vec());
    catalog.add_index(entry).unwrap();
    let descriptor =
        IndexDescriptor::from_entry(&catalog, catalog.index_by_oid(index_oid).unwrap())
            .unwrap()
            .with_correlation(correlation)
            .with_statistics(pages, tuples);
    let mut registry = IndexRegistry::new();
    registry.add(descriptor);
    let query = analyze_statement(&catalog, sql).unwrap();
    Planner::with_indexes_and_cost_model(&catalog, &registry, CostModel::new())
        .plan(&query)
        .unwrap()
}

fn has_node(plan: &Plan, name: &str) -> bool {
    plan_contains(plan, |node| node.node_name() == name)
}

fn find_seq_scan_filter(plan: &Plan, alias: &str) -> Option<rusty_planner::Expr> {
    if let Plan::SeqScan(scan) = plan {
        if scan.alias == alias {
            return scan.filter.clone();
        }
    }
    plan.children()
        .iter()
        .find_map(|child| find_seq_scan_filter(child, alias))
}

fn find_subquery_scan(plan: &Plan) -> Option<&rusty_planner::plan::SubqueryScan> {
    if let Plan::SubqueryScan(scan) = plan {
        return Some(scan);
    }
    plan.children()
        .iter()
        .find_map(|child| find_subquery_scan(child))
}

fn find_hash_join(plan: &Plan, join_type: JoinType) -> Option<&rusty_planner::plan::HashJoin> {
    if let Plan::HashJoin(join) = plan {
        if join.join_type == join_type {
            return Some(join);
        }
    }
    plan.children()
        .iter()
        .find_map(|child| find_hash_join(child, join_type))
}

#[test]
fn no_index_means_sequential_scan() {
    let plan = plan("SELECT id FROM users WHERE id = 1");
    assert!(has_node(&plan, "Seq Scan"));
    assert!(!has_node(&plan, "Index Scan"));
}

#[test]
fn correlated_index_produces_index_only_scan() {
    let plan = plan_indexed("SELECT id FROM users WHERE id = 1", &[1], 1.0, |_| {});
    assert!(has_node(&plan, "Index Only Scan"));
}

#[test]
fn uncorrelated_index_prefers_bitmap_for_uncovered_columns() {
    let plan = plan_indexed("SELECT name FROM users WHERE id = 1", &[1], 0.0, |_| {});
    assert!(has_node(&plan, "Bitmap Heap Scan"));
    assert!(has_node(&plan, "Bitmap Index Scan"));
}

#[test]
fn correlated_index_beats_bitmap() {
    let plan = plan_indexed("SELECT name FROM users WHERE id = 1", &[1], 1.0, |_| {});
    assert!(has_node(&plan, "Index Scan"));
    assert!(!has_node(&plan, "Bitmap Heap Scan"));
}

#[test]
fn range_and_in_list_use_indexes() {
    let range = plan_indexed("SELECT id FROM users WHERE id > 500", &[1], 1.0, |_| {});
    assert!(has_node(&range, "Index Only Scan"));
    let in_list = plan_indexed(
        "SELECT id FROM users WHERE id IN (1, 2, 3)",
        &[1],
        1.0,
        |_| {},
    );
    assert!(has_node(&in_list, "Index Only Scan"));
}

#[test]
fn multi_column_index_requires_a_leading_column() {
    let plan = plan_indexed(
        "SELECT name FROM users WHERE name = 'x'",
        &[1, 2],
        1.0,
        |_| {},
    );
    assert!(!has_node(&plan, "Index Scan"));
    assert!(!has_node(&plan, "Index Only Scan"));
    assert!(!has_node(&plan, "Bitmap Heap Scan"));
}

#[test]
fn index_toggles_disable_paths() {
    let plan = plan_indexed("SELECT name FROM users WHERE id = 1", &[1], 1.0, |model| {
        model.enable_indexscan = false;
        model.enable_bitmapscan = false;
    });
    assert!(has_node(&plan, "Seq Scan"));

    let plan = plan_indexed("SELECT name FROM users WHERE id = 1", &[1], 1.0, |model| {
        model.enable_seqscan = false;
    });
    assert!(!has_node(&plan, "Seq Scan"));
}

#[test]
fn index_order_avoids_a_sort() {
    let indexed = plan_indexed(
        "SELECT id FROM users WHERE id > 500 ORDER BY id",
        &[1],
        1.0,
        |_| {},
    );
    assert!(!has_node(&indexed, "Sort"));

    let unindexed = plan("SELECT id FROM users WHERE id > 500 ORDER BY id");
    assert!(has_node(&unindexed, "Sort"));
}

#[test]
fn equality_prefix_exposes_later_index_columns_as_pathkeys() {
    let plan = plan_indexed(
        "SELECT name FROM users WHERE id = 1 ORDER BY name",
        &[1, 2],
        1.0,
        |_| {},
    );
    assert!(!has_node(&plan, "Sort"));
}

// ---------------------------------------------------------------------------
// Subqueries
// ---------------------------------------------------------------------------

#[test]
fn uncorrelated_scalar_is_an_init_plan() {
    let plan = plan("SELECT (SELECT 1)");
    assert!(matches!(plan, Plan::InitPlan(_)));
}

#[test]
fn correlated_scalar_is_a_subplan() {
    let plan = plan(
        "SELECT u.name FROM users u \
         WHERE u.id = (SELECT max(o.user_id) FROM orders o WHERE o.user_id = u.id)",
    );
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::SubPlan(_)
    )));
}

#[test]
fn correlated_exists_is_a_subplan() {
    let plan = plan(
        "SELECT u.name FROM users u \
         WHERE EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.id)",
    );
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::SubPlan(_)
    )));
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::Project(_)
    )));
}

#[test]
fn uncorrelated_exists_is_an_init_plan() {
    let plan = plan("SELECT EXISTS (SELECT 1 FROM orders)");
    assert!(matches!(plan, Plan::InitPlan(_)));
}

#[test]
fn predicate_is_pushed_into_a_plain_from_subquery() {
    let plan = plan("SELECT * FROM (SELECT id, name FROM users WHERE active) s WHERE s.id = 1");
    let filter = find_seq_scan_filter(&plan, "users").expect("users scan with filter");
    let mut vars = Vec::new();
    filter.collect_vars(&mut vars);
    assert!(vars.iter().any(|var| var.name == "id"));
    assert!(vars.iter().any(|var| var.name == "active"));
}

#[test]
fn pushdown_stops_at_a_limited_subquery() {
    let plan = plan("SELECT * FROM (SELECT id FROM users LIMIT 5) s WHERE s.id = 1");
    let scan = find_subquery_scan(&plan).expect("subquery scan");
    assert!(scan.filter.is_some());
}

#[test]
fn where_is_not_pushed_below_an_outer_join() {
    let plan =
        plan("SELECT * FROM users u LEFT JOIN orders o ON u.id = o.user_id WHERE o.total > 10");
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::NestedLoopJoin(join) if join.join_type == JoinType::Left
    )));
    assert!(plan_contains(&plan, |node| matches!(node, Plan::Filter(_))));
    assert!(find_seq_scan_filter(&plan, "u").is_none());
}

#[test]
fn inner_join_where_is_pushed_to_the_scan() {
    let plan = plan("SELECT * FROM users u JOIN orders o ON u.id = o.user_id WHERE u.id = 1");
    assert!(find_seq_scan_filter(&plan, "u").is_some());
}

#[test]
fn any_all_subquery_becomes_a_semi_join() {
    let plan = plan("SELECT id FROM users WHERE id = ANY (SELECT user_id FROM orders)");
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::HashJoin(join) if join.join_type == JoinType::Semi
    )));
}

#[test]
fn any_array_is_represented_as_an_expression() {
    let plan = plan("SELECT id FROM users WHERE id = ANY (ARRAY[1, 2])");
    let text = explain(&plan);
    assert!(text.contains("ANY"));
}

#[test]
fn not_equal_all_subquery_is_a_null_aware_anti_join() {
    let plan = plan("SELECT id FROM users WHERE id <> ALL (SELECT user_id FROM orders)");
    let anti = find_hash_join(&plan, JoinType::Anti).expect("anti join");
    assert!(anti.null_aware);
}

// ---------------------------------------------------------------------------
// Set operations, DISTINCT ON, HAVING
// ---------------------------------------------------------------------------

#[test]
fn union_all_is_an_append() {
    let plan = plan("SELECT id FROM users UNION ALL SELECT id FROM orders");
    let Plan::Append(append) = &plan else {
        panic!("expected Append, got {}", plan.node_name());
    };
    assert_eq!(append.inputs.len(), 2);
}

#[test]
fn union_deduplicates_with_setop() {
    let plan = plan("SELECT id FROM users UNION SELECT id FROM orders");
    let Plan::SetOp(set_op) = &plan else {
        panic!("expected SetOp, got {}", plan.node_name());
    };
    assert_eq!(set_op.op, rusty_planner::query::SetOperationKind::Union);
    assert!(!set_op.all);
    assert!(set_op.stats.rows <= 2000.0);
}

#[test]
fn intersect_and_except_use_setop() {
    for (sql, expected) in [
        (
            "SELECT id FROM users INTERSECT SELECT id FROM orders",
            rusty_planner::query::SetOperationKind::Intersect,
        ),
        (
            "SELECT id FROM users EXCEPT SELECT id FROM orders",
            rusty_planner::query::SetOperationKind::Except,
        ),
    ] {
        let plan = plan(sql);
        let Plan::SetOp(set_op) = &plan else {
            panic!("expected SetOp for {sql}");
        };
        assert_eq!(set_op.op, expected);
    }
}

#[test]
fn union_coerces_column_types() {
    let catalog = test_catalog();
    let query = analyze_statement(
        &catalog,
        "SELECT id FROM users UNION SELECT total FROM orders",
    )
    .unwrap();
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.target_list[0].type_oid(), OID_NUMERIC);
}

#[test]
fn union_column_count_mismatch_is_42601() {
    let err = error("SELECT id, name FROM users UNION SELECT id FROM orders");
    assert_eq!(err.code(), "42601");
}

#[test]
fn union_type_mismatch_is_42804() {
    let err = error("SELECT id FROM users UNION SELECT active FROM users");
    assert_eq!(err.code(), "42804");
}

#[test]
fn union_resolves_unknown_literals_to_text() {
    let catalog = test_catalog();
    let query = analyze_statement(&catalog, "SELECT 'a' UNION SELECT 'b'").unwrap();
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.target_list[0].type_oid(), OID_TEXT);
}

#[test]
fn union_order_by_must_use_output_columns() {
    plan("SELECT id FROM users UNION SELECT id FROM orders ORDER BY id");
    assert_eq!(
        error("SELECT id FROM users UNION SELECT id FROM orders ORDER BY name").code(),
        "42703"
    );
    assert_eq!(
        error("SELECT id FROM users UNION SELECT id FROM orders ORDER BY id + 1").code(),
        "0A000"
    );
}

#[test]
fn distinct_on_sorts_then_deduplicates() {
    let plan = plan("SELECT DISTINCT ON (active) active, id FROM users ORDER BY active, id");
    assert!(matches!(plan, Plan::Unique(_)));
    assert!(has_node(&plan, "Sort"));
}

#[test]
fn distinct_on_must_match_the_order_by_prefix() {
    let err = error("SELECT DISTINCT ON (active) active, id FROM users ORDER BY id");
    assert_eq!(err.code(), "42P10");
}

#[test]
fn having_without_group_by_is_a_single_group_aggregate() {
    let plan = plan("SELECT count(*) FROM users HAVING count(*) > 0");
    assert!(has_node(&plan, "HashAggregate"));
    assert!(has_node(&plan, "Filter"));
}

#[test]
fn having_without_group_by_rejects_ungrouped_columns() {
    let err = error("SELECT id FROM users HAVING id > 1");
    assert_eq!(err.code(), "42803");
}

#[test]
fn grouping_sets_plan_as_expanded_aggregates() {
    let text = explain(&plan(
        "SELECT id, count(*) FROM users GROUP BY GROUPING SETS ((id))",
    ));
    assert!(text.contains("Aggregate"), "{text}");
}

#[test]
fn explain_golden_index_only_scan() {
    let plan = plan_indexed("SELECT id FROM users WHERE id = 1", &[1], 1.0, |_| {});
    let expected = "\
Project  (cost=4.03..4.16 rows=5 width=4)
  Output: users.id
  ->  Index Only Scan using users_idx on users  (cost=4.03..4.11 rows=5 width=61)
        Index Cond: (users.id = 1)
        Heap Fetches: 1
";
    assert_eq!(explain(&plan), expected);
}

#[test]
fn explain_renders_new_nodes() {
    let index_plan = plan_indexed("SELECT id FROM users WHERE id = 1", &[1], 1.0, |_| {});
    let text = explain(&index_plan);
    assert!(text.contains("Index Only Scan using users_idx on users"));
    assert!(text.contains("Index Cond: (users.id = 1)"));

    let semi = explain(&plan(
        "SELECT id FROM users WHERE id IN (SELECT id FROM orders)",
    ));
    assert!(semi.contains("Hash Semi Join"));
    assert!(semi.contains("Hash Cond:"));

    let union = explain(&plan(
        "SELECT id FROM users UNION ALL SELECT id FROM orders",
    ));
    assert!(union.contains("Append"));

    let subquery = explain(&plan("SELECT (SELECT 1)"));
    assert!(subquery.contains("InitPlan 1"));
}

// ---------------------------------------------------------------------------
// Partial indexes, expression indexes and ordering-only paths
// ---------------------------------------------------------------------------

#[test]
fn partial_index_is_used_when_the_predicate_is_implied() {
    let plan = plan_indexed_custom(
        "SELECT id FROM users WHERE active AND id = 1",
        |entry| entry.with_columns(vec![1]).with_predicate("active"),
        1.0,
        |_| {},
    );
    assert!(has_node(&plan, "Index Scan"));
}

#[test]
fn partial_index_is_skipped_without_the_predicate() {
    let plan = plan_indexed_custom(
        "SELECT id FROM users WHERE id = 1",
        |entry| entry.with_columns(vec![1]).with_predicate("active"),
        1.0,
        |_| {},
    );
    assert!(has_node(&plan, "Seq Scan"));
    assert!(!has_node(&plan, "Index Scan"));
}

#[test]
fn partial_index_or_predicate_needs_one_matching_branch() {
    let used = plan_indexed_custom(
        "SELECT id FROM users WHERE active AND id = 1",
        |entry| {
            entry
                .with_columns(vec![1])
                .with_predicate("active OR id > 0")
        },
        1.0,
        |_| {},
    );
    assert!(has_node(&used, "Index Scan"));

    let unused = plan_indexed_custom(
        "SELECT id FROM users WHERE id = 1",
        |entry| {
            entry
                .with_columns(vec![1])
                .with_predicate("active OR id > 0")
        },
        1.0,
        |_| {},
    );
    assert!(has_node(&unused, "Seq Scan"));
}

#[test]
fn partial_index_range_implication_is_syntactic() {
    let exact = plan_indexed_custom(
        "SELECT id FROM users WHERE id > 0",
        |entry| entry.with_columns(vec![1]).with_predicate("id > 0"),
        1.0,
        |_| {},
    );
    assert!(has_node(&exact, "Index Scan") || has_node(&exact, "Index Only Scan"));

    let narrower = plan_indexed_custom(
        "SELECT id FROM users WHERE id > 5",
        |entry| entry.with_columns(vec![1]).with_predicate("id > 0"),
        1.0,
        |_| {},
    );
    assert!(has_node(&narrower, "Seq Scan"));
}

#[test]
fn expression_index_matches_a_filter() {
    let plan = plan_indexed_custom(
        "SELECT id FROM users WHERE id + 1 = 10",
        |entry| entry.with_columns(vec![0]).with_expression("id + 1"),
        1.0,
        |_| {},
    );
    assert!(has_node(&plan, "Index Scan"));
    assert!(!has_node(&plan, "Sort"));
}

#[test]
fn expression_index_provides_ordering() {
    let plan = plan_indexed_custom(
        "SELECT id FROM users ORDER BY id + 1",
        |entry| entry.with_columns(vec![0]).with_expression("id + 1"),
        1.0,
        |_| {},
    );
    assert!(has_node(&plan, "Index Scan"));
    assert!(!has_node(&plan, "Sort"));
}

#[test]
fn ordering_only_index_replaces_a_sort() {
    let plan = plan_indexed("SELECT id FROM users ORDER BY id", &[1], 1.0, |_| {});
    assert!(has_node(&plan, "Index Only Scan"));
    assert!(!has_node(&plan, "Sort"));
}

#[test]
fn ordering_only_path_respects_indexscan_toggle() {
    let plan = plan_indexed("SELECT id FROM users ORDER BY id", &[1], 1.0, |model| {
        model.enable_indexscan = false;
    });
    assert!(has_node(&plan, "Sort"));
}

#[test]
fn correlation_changes_the_chosen_path_and_cost() {
    let scattered = plan_indexed("SELECT name FROM users WHERE id = 1", &[1], 0.0, |_| {});
    let clustered = plan_indexed("SELECT name FROM users WHERE id = 1", &[1], 1.0, |_| {});
    assert!(has_node(&scattered, "Bitmap Heap Scan"));
    assert!(has_node(&clustered, "Index Scan"));
    assert!(clustered.total_cost() < scattered.total_cost());
}

#[test]
fn explicit_index_statistics_change_the_cost() {
    let tiny = plan_indexed_stats("SELECT name FROM users WHERE id = 1", &[1], 0.0, 1.0, 50.0);
    let large = plan_indexed_stats(
        "SELECT name FROM users WHERE id = 1",
        &[1],
        0.0,
        200.0,
        50_000.0,
    );
    assert!(large.total_cost() > tiny.total_cost());
}

#[test]
fn bitmap_toggle_switches_between_bitmap_and_seq_scan() {
    let with_bitmap = plan_indexed("SELECT name FROM users WHERE id = 1", &[1], 0.0, |_| {});
    assert!(has_node(&with_bitmap, "Bitmap Heap Scan"));

    let without_bitmap = plan_indexed("SELECT name FROM users WHERE id = 1", &[1], 0.0, |model| {
        model.enable_bitmapscan = false
    });
    assert!(!has_node(&without_bitmap, "Bitmap Heap Scan"));
}

#[test]
fn seqscan_toggle_forces_an_index_path() {
    let plan = plan_indexed("SELECT name FROM users WHERE id = 1", &[1], 0.0, |model| {
        model.enable_seqscan = false;
        model.enable_bitmapscan = false;
    });
    assert!(has_node(&plan, "Index Scan"));
    assert!(!has_node(&plan, "Seq Scan"));
}

// ---------------------------------------------------------------------------
// Null-aware anti join
// ---------------------------------------------------------------------------

#[test]
fn not_in_uses_a_null_aware_anti_join() {
    let plan = plan("SELECT id FROM users WHERE id NOT IN (SELECT user_id FROM orders)");
    let anti = find_hash_join(&plan, JoinType::Anti).expect("anti join");
    assert!(anti.null_aware);
    assert!(anti.join_filter.is_some());
}

#[test]
fn not_in_with_a_null_subquery_returns_no_rows() {
    let plan = plan("SELECT id FROM users WHERE id NOT IN (SELECT NULL::int)");
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::Filter(filter) if filter.stats.rows == 0.0
    )));
}

#[test]
fn not_in_that_cannot_be_a_join_stays_a_subplan() {
    let plan = plan(
        "SELECT id FROM users u \
         WHERE u.id NOT IN (SELECT o.user_id FROM orders o WHERE o.user_id = u.id)",
    );
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::SubPlan(_)
    )));
}

#[test]
fn in_subquery_semi_join_is_not_null_aware() {
    let plan = plan("SELECT id FROM users WHERE id IN (SELECT user_id FROM orders)");
    let semi = find_hash_join(&plan, JoinType::Semi).expect("semi join");
    assert!(!semi.null_aware);
}

// ---------------------------------------------------------------------------
// EXPLAIN for the refined nodes
// ---------------------------------------------------------------------------

#[test]
fn explain_golden_bitmap_scan() {
    let plan = plan_indexed("SELECT name FROM users WHERE id = 1", &[1], 0.0, |_| {});
    let expected = "\
Project  (cost=4.00..8.16 rows=5 width=32)
  Output: users.name
  ->  Bitmap Heap Scan on users  (cost=4.00..8.11 rows=5 width=61)
        Recheck Cond: (users.id = 1)
        ->  Bitmap Index Scan on users_idx  (cost=4.00..4.04 rows=5 width=0)
              Index Cond: (users.id = 1)
";
    assert_eq!(explain(&plan), expected);
}

#[test]
fn lateral_uncorrelated_and_correlated_are_planned() {
    let planned = plan("SELECT * FROM users u, LATERAL (SELECT 1 AS x) s");
    assert!(plan_contains(&planned, |node| matches!(
        node,
        Plan::SubqueryScan(scan) if !scan.correlated
    )));

    let planned = plan("SELECT * FROM users u, LATERAL (SELECT u.id) s");
    assert!(plan_contains(&planned, |node| matches!(
        node,
        Plan::SubqueryScan(scan) if scan.correlated && !scan.params.is_empty()
    )));
}

#[test]
fn explain_renders_null_aware_anti_join() {
    let text = explain(&plan(
        "SELECT id FROM users WHERE id NOT IN (SELECT user_id FROM orders)",
    ));
    assert!(text.contains("Hash Anti Join"));
    assert!(text.contains("Join Filter:"));
}

#[test]
fn explain_renders_setop_and_subquery_scan() {
    let intersect = explain(&plan(
        "SELECT id FROM users INTERSECT SELECT id FROM orders",
    ));
    assert!(intersect.contains("SetOp Intersect"));

    let subquery = explain(&plan("SELECT * FROM (SELECT id FROM users) s"));
    assert!(subquery.contains("Subquery Scan on s"));
}

// ---------------------------------------------------------------------------
// Extended AST adaptations
// ---------------------------------------------------------------------------

fn analyze_one(sql: &str) -> Query {
    let catalog = test_catalog();
    analyze_statement(&catalog, sql).unwrap()
}

#[test]
fn grouping_sets_rollup_and_cube_plan() {
    for sql in [
        "SELECT id, count(*) FROM users GROUP BY GROUPING SETS ((id))",
        "SELECT id, count(*) FROM users GROUP BY ROLLUP (id)",
        "SELECT id, count(*) FROM users GROUP BY CUBE (id)",
    ] {
        let text = explain(&plan(sql));
        assert!(text.contains("Aggregate"), "{sql}: {text}");
    }
}

#[test]
fn interval_literal_gets_the_interval_oid() {
    let query = analyze_one("SELECT INTERVAL '1 day'");
    let Query::Select(select) = query else {
        panic!("expected SELECT");
    };
    assert_eq!(select.target_list[0].type_oid(), OID_INTERVAL);
}

#[test]
fn typed_literals_get_their_oids() {
    for (sql, expected) in [
        ("SELECT DATE '2020-01-01'", OID_DATE),
        ("SELECT TIME '12:00:00'", OID_TIME),
        ("SELECT TIMESTAMP '2020-01-01 12:00:00'", OID_TIMESTAMP),
        (
            "SELECT TIMESTAMP WITH TIME ZONE '2020-01-01 12:00:00+00'",
            OID_TIMESTAMPTZ,
        ),
    ] {
        let query = analyze_one(sql);
        let Query::Select(select) = query else {
            panic!("expected SELECT");
        };
        assert_eq!(select.target_list[0].type_oid(), expected, "{sql}");
    }
}

#[test]
fn bit_and_hex_strings_map_to_bit_and_bytea() {
    let bit = analyze_one("SELECT B'1010'");
    let Query::Select(bit) = bit else {
        panic!("expected SELECT");
    };
    assert_eq!(bit.target_list[0].type_oid(), OID_BIT);

    let hex = analyze_one("SELECT X'FF'");
    let Query::Select(hex) = hex else {
        panic!("expected SELECT");
    };
    assert_eq!(hex.target_list[0].type_oid(), OID_BYTEA);
}

#[test]
fn window_function_calls_are_planned() {
    let plan = plan("SELECT count(*) OVER () FROM users");
    assert!(has_node(&plan, "WindowAgg"));
}

#[test]
fn create_table_records_the_access_method() {
    let query = analyze_one(
        "CREATE TABLE metrics (id int, name text NOT NULL) \
         USING columnar WITH (fillfactor = 70) TABLESPACE fast",
    );
    let Query::CreateTable(create) = query else {
        panic!("expected CREATE TABLE");
    };
    assert_eq!(create.relation_name, "metrics");
    assert_eq!(create.namespace_name, "public");
    assert_eq!(create.access_method, "columnar");
    assert_eq!(create.columns.len(), 2);
    assert!(create.columns[1].not_null);
    assert_eq!(create.ignored_storage_parameters, ["fillfactor"]);
    assert_eq!(create.ignored_tablespace.as_deref(), Some("fast"));
}

#[test]
fn create_table_defaults_to_heap() {
    let query = analyze_one("CREATE TABLE plain (id int)");
    let Query::CreateTable(create) = query else {
        panic!("expected CREATE TABLE");
    };
    assert_eq!(create.access_method, "heap");
    assert!(create.ignored_storage_parameters.is_empty());
    assert!(create.ignored_tablespace.is_none());
}

#[test]
fn create_table_with_partition_by_is_planned() {
    let plan = plan("CREATE TABLE parted (id int) PARTITION BY RANGE (id)");
    assert_eq!(plan.node_name(), "Create Table");
    let text = explain(&plan);
    assert!(text.contains("Create Table on parted"));
}

#[test]
fn create_table_plan_renders_in_explain() {
    let plan = plan("CREATE TABLE metrics (id int) USING columnar");
    assert_eq!(plan.node_name(), "Create Table");
    let text = explain(&plan);
    assert!(text.contains("Create Table on metrics"));
    assert!(text.contains("Access Method: columnar"));
}

// ---------------------------------------------------------------------------
// Window functions
// ---------------------------------------------------------------------------

fn count_nodes(plan: &Plan, name: &str) -> usize {
    let mut count = usize::from(plan.node_name() == name);
    for child in plan.children() {
        count += count_nodes(child, name);
    }
    count
}

#[test]
fn single_window_function_is_planned() {
    let plan = plan("SELECT row_number() OVER () FROM users");
    assert!(has_node(&plan, "WindowAgg"));
}

#[test]
fn window_partition_and_order_insert_a_sort() {
    let plan = plan("SELECT row_number() OVER (PARTITION BY active ORDER BY id) FROM users");
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::WindowAgg(window)
            if !window.partition_by.is_empty() && !window.order_by.is_empty()
    )));
    assert!(has_node(&plan, "Sort"));
}

#[test]
fn shared_window_specs_share_one_window_agg() {
    let plan = plan("SELECT row_number() OVER (ORDER BY id), rank() OVER (ORDER BY id) FROM users");
    assert_eq!(count_nodes(&plan, "WindowAgg"), 1);
}

#[test]
fn different_order_specs_chain_window_aggs() {
    let plan =
        plan("SELECT row_number() OVER (ORDER BY id), rank() OVER (ORDER BY name) FROM users");
    assert_eq!(count_nodes(&plan, "WindowAgg"), 2);
}

#[test]
fn different_frames_chain_window_aggs() {
    let plan = plan(
        "SELECT row_number() OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW), \
         rank() OVER (ORDER BY id RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM users",
    );
    assert_eq!(count_nodes(&plan, "WindowAgg"), 2);
}

#[test]
fn frame_variants_are_rendered() {
    let rows = explain(&plan(
        "SELECT sum(id) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM users",
    ));
    assert!(
        rows.contains("ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING"),
        "{rows}"
    );

    let excluded = explain(&plan(
        "SELECT sum(id) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW EXCLUDE TIES) FROM users",
    ));
    assert!(excluded.contains("EXCLUDE TIES"), "{excluded}");

    let groups = explain(&plan(
        "SELECT sum(id) OVER (ORDER BY id GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM users",
    ));
    assert!(
        groups.contains("GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING"),
        "{groups}"
    );
}

#[test]
fn default_frame_is_range_unbounded_to_current_row_when_ordered() {
    let text = explain(&plan("SELECT row_number() OVER (ORDER BY id) FROM users"));
    assert!(
        text.contains("RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW"),
        "{text}"
    );
}

#[test]
fn named_window_is_resolved() {
    let plan =
        plan("SELECT row_number() OVER w FROM users WINDOW w AS (PARTITION BY active ORDER BY id)");
    let text = explain(&plan);
    assert!(text.contains("Partition Key: users.active"), "{text}");
    assert!(text.contains("Order Key: users.id"), "{text}");
}

#[test]
fn named_window_inherits_from_its_base() {
    let plan = plan(
        "SELECT row_number() OVER w2 FROM users \
         WINDOW w AS (PARTITION BY active), w2 AS (w ORDER BY id)",
    );
    let text = explain(&plan);
    assert!(text.contains("Partition Key: users.active"), "{text}");
    assert!(text.contains("Order Key: users.id"), "{text}");
}

#[test]
fn missing_named_window_is_42704() {
    let err = error("SELECT row_number() OVER missing FROM users");
    assert_eq!(err.code(), "42704");
}

#[test]
fn window_in_where_is_42p20() {
    let err = error("SELECT id FROM users WHERE row_number() OVER () = 1");
    assert_eq!(err.code(), "42P20");
}

#[test]
fn window_in_group_by_is_42p20() {
    let err = error("SELECT id FROM users GROUP BY row_number() OVER ()");
    assert_eq!(err.code(), "42P20");
}

#[test]
fn window_in_having_is_42p20() {
    let err = error("SELECT count(*) FROM users HAVING row_number() OVER () = 1");
    assert_eq!(err.code(), "42P20");
}

#[test]
fn distinct_is_applied_after_windows() {
    let plan = plan("SELECT DISTINCT row_number() OVER () FROM users");
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::HashAggregate(aggregate)
            if plan_contains(&aggregate.input, |inner| matches!(inner, Plan::WindowAgg(_)))
    )));
}

#[test]
fn window_over_grouped_output() {
    let plan =
        plan("SELECT active, sum(count(*)) OVER (ORDER BY active) FROM users GROUP BY active");
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::WindowAgg(window)
            if plan_contains(&window.input, |inner| matches!(inner, Plan::HashAggregate(_)))
    )));
}

#[test]
fn window_function_result_types() {
    for (sql, expected) in [
        ("SELECT row_number() OVER () FROM users", OID_INT8),
        ("SELECT percent_rank() OVER () FROM users", OID_FLOAT8),
        ("SELECT ntile(2) OVER () FROM users", OID_INT4),
        ("SELECT lag(id) OVER () FROM users", OID_INT4),
        ("SELECT avg(id) OVER () FROM users", OID_NUMERIC),
        ("SELECT count(*) OVER () FROM users", OID_INT8),
    ] {
        let query = analyze_one(sql);
        let Query::Select(select) = query else {
            panic!("expected SELECT");
        };
        assert_eq!(select.target_list[0].type_oid(), expected, "{sql}");
    }
}

#[test]
fn invalid_window_argument_count_is_42601() {
    let err = error("SELECT ntile() OVER () FROM users");
    assert_eq!(err.code(), "42601");
}

#[test]
fn unknown_window_function_is_0a000() {
    let err = error("SELECT mystery() OVER () FROM users");
    assert_eq!(err.code(), "0A000");
}

#[test]
fn filter_on_a_window_function_is_planned() {
    let plan = plan("SELECT count(*) FILTER (WHERE active) OVER () FROM users");
    let window = find_node(&plan, |node| matches!(node, Plan::WindowAgg(_))).expect("window");
    let Plan::WindowAgg(window) = window else {
        unreachable!()
    };
    assert_eq!(window.functions.len(), 1);
    assert!(window.functions[0].filter.is_some());
}

#[test]
fn sort_is_reused_when_a_later_window_extends_the_order() {
    let plan =
        plan("SELECT row_number() OVER (ORDER BY id, name), rank() OVER (ORDER BY id) FROM users");
    assert_eq!(count_nodes(&plan, "WindowAgg"), 2);
    assert_eq!(count_nodes(&plan, "Sort"), 1);
}

#[test]
fn window_in_order_by_only_is_planned() {
    let plan = plan("SELECT id FROM users ORDER BY row_number() OVER (ORDER BY id)");
    assert!(has_node(&plan, "WindowAgg"));
}

#[test]
fn count_star_window_renders_its_star() {
    let text = explain(&plan("SELECT count(*) OVER () FROM users"));
    assert!(text.contains("count(*)"), "{text}");
}

#[test]
fn explain_golden_window_agg() {
    let plan = plan("SELECT row_number() OVER (PARTITION BY active ORDER BY id) FROM users");
    let expected = "\
Project  (cost=22.50..99.83 rows=1000 width=8)
  Output: row_number() OVER (PARTITION BY users.active ORDER BY users.id RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)
  ->  WindowAgg  (cost=22.50..89.83 rows=1000 width=45)
        Partition Key: users.active
        Order Key: users.id
        Frame: RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW
        Window Functions: row_number()
        ->  Sort  (cost=22.50..82.33 rows=1000 width=61)
              Sort Key: users.active, users.id
              ->  Seq Scan on users  (cost=10.00..22.50 rows=1000 width=61)
";
    assert_eq!(explain(&plan), expected);
}

// ---------------------------------------------------------------------------
// Merge joins, wider search, parallel paths and pathkeys
// ---------------------------------------------------------------------------

fn plan_with_model(sql: &str, configure: impl Fn(&mut CostModel)) -> Plan {
    let catalog = test_catalog();
    let query = analyze_statement(&catalog, sql).unwrap();
    let mut model = CostModel::new();
    configure(&mut model);
    Planner::with_cost_model(&catalog, model)
        .plan(&query)
        .unwrap()
}

fn find_node(plan: &Plan, predicate: impl Fn(&Plan) -> bool + Copy) -> Option<&Plan> {
    if predicate(plan) {
        return Some(plan);
    }
    plan.children()
        .iter()
        .find_map(|child| find_node(child, predicate))
}

fn collect_seq_scans(plan: &Plan, out: &mut Vec<(Cost, f64)>) {
    if let Plan::SeqScan(scan) = plan {
        out.push((scan.stats.cost, scan.stats.rows));
    }
    for child in plan.children() {
        collect_seq_scans(child, out);
    }
}

fn first_join(plan: &Plan) -> Option<&Plan> {
    if matches!(
        plan,
        Plan::HashJoin(_) | Plan::MergeJoin(_) | Plan::NestedLoopJoin(_)
    ) {
        return Some(plan);
    }
    plan.children().iter().find_map(|child| first_join(child))
}

fn permutations(items: &mut [usize], start: usize, visit: &mut impl FnMut(&[usize])) {
    if start == items.len() {
        visit(items);
        return;
    }
    for index in start..items.len() {
        items.swap(start, index);
        permutations(items, start + 1, visit);
        items.swap(start, index);
    }
}

/// Best left-deep hash-join cost over every relation order.
fn brute_force_hash_cost(model: &CostModel, scans: &[(Cost, f64)]) -> f64 {
    let mut order: Vec<usize> = (0..scans.len()).collect();
    let mut best = f64::INFINITY;
    permutations(&mut order, 0, &mut |order| {
        let mut cost = scans[order[0]].0;
        let mut rows = scans[order[0]].1;
        for index in &order[1..] {
            let (next_cost, next_rows) = scans[*index];
            let selectivity = 1.0 / rows.max(next_rows);
            cost = model.hash_join(cost, next_cost, rows, next_rows, selectivity);
            rows = rows * next_rows * selectivity;
        }
        best = best.min(cost.total);
    });
    best
}

#[test]
fn merge_join_is_selected_when_hash_and_nestloop_are_disabled() {
    let plan = plan_with_model(
        "SELECT * FROM users u JOIN orders o ON u.id = o.user_id",
        |model| {
            model.enable_hashjoin = false;
            model.enable_nestloop = false;
        },
    );
    assert!(has_node(&plan, "Merge Join"));
}

#[test]
fn merge_join_sorts_both_unsorted_inputs() {
    let plan = plan_with_model(
        "SELECT * FROM users u JOIN orders o ON u.id = o.user_id",
        |model| {
            model.enable_hashjoin = false;
            model.enable_nestloop = false;
        },
    );
    assert_eq!(count_nodes(&plan, "Sort"), 2);
}

#[test]
fn merge_join_reuses_a_sorted_index_input() {
    let plan = plan_indexed_custom(
        "SELECT * FROM users u JOIN orders o ON u.id = o.user_id WHERE u.id > 500",
        |entry| entry.with_columns(vec![1]),
        1.0,
        |model| {
            model.enable_hashjoin = false;
            model.enable_nestloop = false;
        },
    );
    assert!(has_node(&plan, "Merge Join"));
    assert_eq!(count_nodes(&plan, "Sort"), 1);
}

#[test]
fn merge_join_toggle_disables_the_path() {
    let plan = plan_with_model(
        "SELECT * FROM users u JOIN orders o ON u.id = o.user_id",
        |model| {
            model.enable_hashjoin = false;
            model.enable_mergejoin = false;
        },
    );
    assert!(!has_node(&plan, "Merge Join"));
    assert!(has_node(&plan, "Nested Loop"));
}

#[test]
fn merge_semi_join_is_generated() {
    let plan = plan_with_model(
        "SELECT id FROM users WHERE id IN (SELECT user_id FROM orders)",
        |model| model.enable_hashjoin = false,
    );
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::MergeJoin(join) if join.join_type == JoinType::Semi
    )));
}

#[test]
fn merge_anti_join_is_null_aware() {
    let plan = plan_with_model(
        "SELECT id FROM users WHERE id NOT IN (SELECT user_id FROM orders)",
        |model| model.enable_hashjoin = false,
    );
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::MergeJoin(join) if join.join_type == JoinType::Anti && join.null_aware
    )));
}

#[test]
fn five_relation_dp_is_not_worse_than_brute_force() {
    let plan = plan(
        "SELECT * FROM a, b, c, d, e \
         WHERE a.id = b.id AND b.id = c.id AND c.id = d.id AND d.id = e.id",
    );
    let join = first_join(&plan).expect("join");
    let mut scans = Vec::new();
    collect_seq_scans(&plan, &mut scans);
    assert_eq!(scans.len(), 5);
    let brute = brute_force_hash_cost(&CostModel::new(), &scans);
    assert!(
        join.total_cost() <= brute + 1e-6,
        "planner {} vs brute force {brute}",
        join.total_cost()
    );
}

#[test]
fn eight_relation_query_stays_in_dp() {
    let plan = plan(
        "SELECT * FROM a x1, a x2, a x3, a x4, a x5, a x6, a x7, a x8 \
         WHERE x1.id = x2.id AND x2.id = x3.id AND x3.id = x4.id \
           AND x4.id = x5.id AND x5.id = x6.id AND x6.id = x7.id AND x7.id = x8.id",
    );
    assert_eq!(count_joins(&plan), 7);
}

#[test]
fn nine_relation_query_falls_back_to_greedy() {
    let plan = plan(
        "SELECT * FROM a x1, a x2, a x3, a x4, a x5, a x6, a x7, a x8, a x9 \
         WHERE x1.id = x2.id AND x2.id = x3.id AND x3.id = x4.id \
           AND x4.id = x5.id AND x5.id = x6.id AND x6.id = x7.id \
           AND x7.id = x8.id AND x8.id = x9.id",
    );
    assert_eq!(count_joins(&plan), 8);
}

#[test]
fn parallel_gather_is_chosen_with_knobs_enabled() {
    let plan = plan_with_model("SELECT * FROM users", |model| {
        model.min_parallel_table_scan_size = 1.0;
        model.max_parallel_workers_per_gather = 4;
        model.parallel_setup_cost = 0.0;
        model.parallel_tuple_cost = 0.0;
    });
    let gather = find_node(&plan, |node| matches!(node, Plan::Gather(_))).expect("gather");
    let Plan::Gather(gather) = gather else {
        unreachable!()
    };
    assert!(gather.workers > 0);
    assert!(matches!(*gather.input, Plan::SeqScan(ref scan) if scan.parallel_aware));
}

#[test]
fn no_gather_when_workers_are_disabled() {
    let plan = plan_with_model("SELECT * FROM users", |model| {
        model.min_parallel_table_scan_size = 1.0;
        model.max_parallel_workers_per_gather = 0;
    });
    assert!(!has_node(&plan, "Gather"));
}

#[test]
fn no_gather_below_the_minimum_size() {
    let plan = plan_with_model("SELECT * FROM users", |model| {
        model.max_parallel_workers_per_gather = 4;
        model.parallel_setup_cost = 0.0;
    });
    assert!(!has_node(&plan, "Gather"));
}

#[test]
fn parallel_hash_join_is_wrapped_in_gather() {
    let plan = plan_with_model(
        "SELECT * FROM users u JOIN orders o ON u.id = o.user_id",
        |model| {
            model.min_parallel_table_scan_size = 1.0;
            model.max_parallel_workers_per_gather = 4;
            model.parallel_setup_cost = 0.0;
            model.parallel_tuple_cost = 0.0;
            model.enable_mergejoin = false;
            model.enable_nestloop = false;
        },
    );
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::Gather(gather) if matches!(*gather.input, Plan::HashJoin(_))
    )));
}

#[test]
fn gather_workers_are_capped_by_the_knob() {
    let plan = plan_with_model("SELECT * FROM users", |model| {
        model.min_parallel_table_scan_size = 1.0;
        model.max_parallel_workers_per_gather = 2;
        model.parallel_setup_cost = 0.0;
        model.parallel_tuple_cost = 0.0;
    });
    let gather = find_node(&plan, |node| matches!(node, Plan::Gather(_))).expect("gather");
    let Plan::Gather(gather) = gather else {
        unreachable!()
    };
    assert_eq!(gather.workers, 2);
}

#[test]
fn hash_aggregate_exposes_group_pathkeys() {
    let plan = plan("SELECT active, count(*) FROM users GROUP BY active");
    let aggregate =
        find_node(&plan, |node| matches!(node, Plan::HashAggregate(_))).expect("aggregate");
    assert!(!aggregate.pathkeys().is_empty());
}

#[test]
fn window_aggregate_exposes_order_pathkeys() {
    let plan = plan("SELECT row_number() OVER (PARTITION BY active ORDER BY id) FROM users");
    let window = find_node(&plan, |node| matches!(node, Plan::WindowAgg(_))).expect("window");
    assert_eq!(window.pathkeys().len(), 2);
}

#[test]
fn merge_join_exposes_merge_pathkeys() {
    let plan = plan_with_model(
        "SELECT * FROM users u JOIN orders o ON u.id = o.user_id",
        |model| {
            model.enable_hashjoin = false;
            model.enable_nestloop = false;
        },
    );
    let merge = find_node(&plan, |node| matches!(node, Plan::MergeJoin(_))).expect("merge");
    assert!(!merge.pathkeys().is_empty());
}

#[test]
fn union_all_inherits_ordered_branch_pathkeys() {
    let plan = plan(
        "(SELECT id FROM users ORDER BY id) \
         UNION ALL (SELECT id FROM orders ORDER BY id)",
    );
    let append = find_node(&plan, |node| matches!(node, Plan::Append(_))).expect("append");
    assert!(!append.pathkeys().is_empty());
}

#[test]
fn explain_golden_gather() {
    let plan = plan_with_model("SELECT * FROM users", |model| {
        model.min_parallel_table_scan_size = 1.0;
        model.max_parallel_workers_per_gather = 4;
        model.parallel_setup_cost = 0.0;
        model.parallel_tuple_cost = 0.0;
    });
    let expected = "\
Project  (cost=3.33..17.50 rows=1000 width=37)
  Output: users.id, users.name, users.active
  ->  Gather  (cost=3.33..7.50 rows=1000 width=61)
        Workers Planned: 3
        ->  Seq Scan on users  (cost=10.00..22.50 rows=1000 width=61)
";
    assert_eq!(explain(&plan), expected);
}

#[test]
fn explain_renders_merge_join_and_gather() {
    let merge = explain(&plan_with_model(
        "SELECT * FROM users u JOIN orders o ON u.id = o.user_id",
        |model| {
            model.enable_hashjoin = false;
            model.enable_nestloop = false;
        },
    ));
    assert!(merge.contains("Merge Join"), "{merge}");
    assert!(merge.contains("Merge Cond:"), "{merge}");

    let gather = explain(&plan_with_model("SELECT * FROM users", |model| {
        model.min_parallel_table_scan_size = 1.0;
        model.max_parallel_workers_per_gather = 4;
        model.parallel_setup_cost = 0.0;
        model.parallel_tuple_cost = 0.0;
    }));
    assert!(gather.contains("Gather"), "{gather}");
    assert!(gather.contains("Workers Planned:"), "{gather}");
    assert!(
        gather.contains("Parallel Seq Scan") || gather.contains("Seq Scan"),
        "{gather}"
    );
}

// ---------------------------------------------------------------------------
// GROUPING materialization, set-op strategies, visibility map, outer merge
// joins, DISTINCT ON paths and calibration
// ---------------------------------------------------------------------------

fn find_grouping(plan: &Plan) -> Option<&GroupingPlan> {
    if let Plan::Grouping(grouping) = plan {
        return Some(grouping);
    }
    plan.children().iter().find_map(|child| match child {
        Plan::Grouping(grouping) => Some(grouping),
        _ => find_grouping(child),
    })
}

#[test]
fn grouping_masks_for_multiple_sets() {
    let plan = plan(
        "SELECT a.id, b.id, count(*) FROM a, b \
         GROUP BY GROUPING SETS ((a.id, b.id), (a.id), ())",
    );
    let grouping = find_grouping(&plan).expect("grouping node");
    assert_eq!(grouping.set_masks, [0, 1, 3]);
}

#[test]
fn rollup_masks_match_its_prefix_sets() {
    let plan = plan("SELECT a.id, b.id, count(*) FROM a, b GROUP BY ROLLUP (a.id, b.id)");
    let grouping = find_grouping(&plan).expect("grouping node");
    assert_eq!(grouping.set_masks, [0, 1, 3]);
}

#[test]
fn cube_masks_cover_every_subset() {
    let plan = plan("SELECT a.id, b.id, count(*) FROM a, b GROUP BY CUBE (a.id, b.id)");
    let grouping = find_grouping(&plan).expect("grouping node");
    let mut masks = grouping.set_masks.clone();
    masks.sort_unstable();
    assert_eq!(masks, [0, 1, 2, 3]);
}

#[test]
fn grouping_expression_renders_its_arguments() {
    let grouping = rusty_planner::Expr::Grouping {
        args: vec![rusty_planner::Expr::Var(rusty_planner::Var {
            varno: 1,
            varattno: 1,
            relation: "a".to_owned(),
            name: "id".to_owned(),
            var_type: OID_INT4,
            varlevelsup: 0,
        })],
        result_type: OID_INT4,
    };
    assert_eq!(
        rusty_planner::explain::render_expr(&grouping),
        "GROUPING(a.id)"
    );
    let text = explain(&plan(
        "SELECT a.id, count(*) FROM a GROUP BY GROUPING SETS ((a.id), ())",
    ));
    assert!(text.contains("Grouping Masks:"), "{text}");
}

#[test]
fn hash_strategy_is_used_when_branches_are_unsorted() {
    let plan = plan("SELECT id FROM users UNION SELECT id FROM orders");
    let Plan::SetOp(set_op) = &plan else {
        panic!("expected SetOp");
    };
    assert_eq!(set_op.strategy, SetOpStrategy::Hash);
    assert!(set_op.pathkeys.is_empty());
}

#[test]
fn sorted_strategy_wins_when_branches_are_ordered() {
    let plan = plan_indexed(
        "(SELECT id FROM users ORDER BY id) UNION (SELECT id FROM users ORDER BY id)",
        &[1],
        1.0,
        |_| {},
    );
    let Plan::SetOp(set_op) = &plan else {
        panic!("expected SetOp, got {}", plan.node_name());
    };
    assert_eq!(set_op.strategy, SetOpStrategy::Sorted);
    assert!(!set_op.pathkeys.is_empty());
}

#[test]
fn intersect_all_and_except_all_keep_duplicate_estimates() {
    let intersect = plan("SELECT id FROM users INTERSECT ALL SELECT id FROM orders");
    let Plan::SetOp(intersect) = &intersect else {
        panic!("expected SetOp");
    };
    assert!(intersect.all);
    assert!(intersect.stats.rows <= 1000.0);

    let except = plan("SELECT id FROM users EXCEPT ALL SELECT id FROM orders");
    let Plan::SetOp(except) = &except else {
        panic!("expected SetOp");
    };
    assert!(except.all);
    assert!(except.stats.rows <= 1000.0);
}

#[test]
fn visibility_map_fraction_changes_index_only_cost() {
    let invisible = plan_indexed_visibility("SELECT id FROM users WHERE id = 1", &[1], 1.0, 0.0);
    let visible = plan_indexed_visibility("SELECT id FROM users WHERE id = 1", &[1], 1.0, 1.0);
    assert!(has_node(&visible, "Index Only Scan"));
    assert!(visible.total_cost() < invisible.total_cost());
    assert!(explain(&visible).contains("Heap Fetches: 0"));
    assert!(explain(&invisible).contains("Heap Fetches: 5"));
}

#[test]
fn merge_join_is_used_for_a_sorted_outer_join_side() {
    let plan = plan_indexed_custom(
        "SELECT * FROM users u LEFT JOIN orders o ON u.id = o.user_id ORDER BY u.id",
        |entry| entry.with_columns(vec![1]),
        1.0,
        |_| {},
    );
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::MergeJoin(join) if join.join_type == JoinType::Left
    )));
}

#[test]
fn distinct_on_uses_the_index_ordering() {
    let plan = plan_indexed(
        "SELECT DISTINCT ON (id) id, name FROM users ORDER BY id",
        &[1],
        1.0,
        |_| {},
    );
    assert!(has_node(&plan, "Unique"));
    assert!(!has_node(&plan, "Sort"));
}

#[test]
fn distinct_on_without_an_index_still_sorts() {
    let plan = plan("SELECT DISTINCT ON (id) id, name FROM users ORDER BY id");
    assert!(has_node(&plan, "Unique"));
    assert!(has_node(&plan, "Sort"));
}

#[test]
fn explain_golden_grouping() {
    let plan = plan("SELECT a.id, b.id FROM a, b GROUP BY GROUPING SETS ((a.id, b.id), (a.id))");
    let expected = "\
Project  (cost=35.00..17525.00 rows=110000 width=8)
  Output: a.id, b.id
  ->  Grouping  (cost=35.00..16425.00 rows=110000 width=12)
        Grouping Key: a.id, b.id
        Grouping Masks: 0, 1
        ->  Append  (cost=35.00..16150.00 rows=110000 width=8)
              ->  HashAggregate  (cost=35.00..12650.00 rows=10000 width=8)
                    Group Key: a.id, b.id
                    ->  Hash Join  (cost=35.00..10050.00 rows=1000000 width=8)
                          ->  Seq Scan on b  (cost=10.00..22.50 rows=1000 width=28)
                          ->  Hash  (cost=10.00..22.50 rows=1000 width=28)
                                ->  Seq Scan on a  (cost=10.00..22.50 rows=1000 width=28)
              ->  HashAggregate  (cost=35.00..13550.00 rows=100000 width=4)
                    Group Key: a.id
                    ->  Hash Join  (cost=35.00..10050.00 rows=1000000 width=8)
                          ->  Seq Scan on b  (cost=10.00..22.50 rows=1000 width=28)
                          ->  Hash  (cost=10.00..22.50 rows=1000 width=28)
                                ->  Seq Scan on a  (cost=10.00..22.50 rows=1000 width=28)
";
    assert_eq!(explain(&plan), expected);
}

#[test]
fn empty_grouping_set_is_a_single_group_aggregate() {
    let plan = plan("SELECT count(*) FROM users GROUP BY ()");
    assert_eq!(count_nodes(&plan, "HashAggregate"), 1);
    let grouping = find_grouping(&plan).expect("grouping node");
    assert_eq!(grouping.set_masks, [0]);
}

#[test]
fn grouping_mask_for_one_column() {
    let plan = plan("SELECT a.id, count(*) FROM a GROUP BY GROUPING SETS ((a.id), ())");
    let grouping = find_grouping(&plan).expect("grouping node");
    assert_eq!(grouping.set_masks, [0, 1]);
}

#[test]
fn intersect_all_keeps_at_least_as_many_rows_as_intersect() {
    let all = plan("SELECT id FROM users INTERSECT ALL SELECT id FROM orders");
    let plain = plan("SELECT id FROM users INTERSECT SELECT id FROM orders");
    assert!(all.rows() >= plain.rows());
}

#[test]
fn except_all_uses_the_set_difference() {
    let all = plan("SELECT id FROM users EXCEPT ALL SELECT id FROM orders");
    let plain = plan("SELECT id FROM users EXCEPT SELECT id FROM orders");
    assert!(all.rows() <= plain.rows());
    assert_eq!(all.rows(), 0.0);
}

#[test]
fn calibration_improves_cost_prediction() {
    let mut model = CostModel::new();
    let points = rusty_planner::BenchmarkPoints::new(vec![
        rusty_planner::BenchmarkPoint {
            seq_pages: 100.0,
            random_pages: 5.0,
            tuples: 10_000.0,
            measured_cost: 100.0 + 20.0 + 200.0,
        },
        rusty_planner::BenchmarkPoint {
            seq_pages: 5.0,
            random_pages: 100.0,
            tuples: 10_000.0,
            measured_cost: 5.0 + 400.0 + 200.0,
        },
        rusty_planner::BenchmarkPoint {
            seq_pages: 50.0,
            random_pages: 50.0,
            tuples: 5_000.0,
            measured_cost: 50.0 + 200.0 + 100.0,
        },
        rusty_planner::BenchmarkPoint {
            seq_pages: 200.0,
            random_pages: 0.0,
            tuples: 1_000.0,
            measured_cost: 200.0 + 0.0 + 20.0,
        },
    ]);
    assert!(model.calibrate(&points));
    assert!((model.seq_page_cost - 1.0).abs() < 1e-9);
    assert!((model.random_page_cost - 4.0).abs() < 1e-9);
    assert!((model.cpu_tuple_cost - 0.02).abs() < 1e-9);
    let small = model.seq_scan(rusty_planner::RelationStats::new(1.0, 100.0, 8), 1.0);
    let large = model.seq_scan(rusty_planner::RelationStats::new(100.0, 100.0, 8), 1.0);
    assert!(large.total > small.total);
}

// ---------------------------------------------------------------------------
// MERGE, CTEs, frame descriptors and calibration persistence
// ---------------------------------------------------------------------------

fn merge_query(sql: &str) -> rusty_planner::MergeQuery {
    match analyze_one(sql) {
        Query::Merge(merge) => merge,
        other => panic!("expected MERGE, got {other:?}"),
    }
}

#[test]
fn merge_update_action_is_planned() {
    let query = merge_query(
        "MERGE INTO users u USING orders o ON u.id = o.user_id \
         WHEN MATCHED THEN UPDATE SET name = 'x'",
    );
    assert_eq!(query.whens.len(), 1);
    assert!(matches!(
        query.whens[0].action,
        rusty_planner::MergeActionPlan::Update(_)
    ));
    let plan = plan(
        "MERGE INTO users u USING orders o ON u.id = o.user_id \
         WHEN MATCHED THEN UPDATE SET name = 'x'",
    );
    assert!(matches!(plan, Plan::Merge(_)));
}

#[test]
fn merge_delete_and_do_nothing_actions_are_planned() {
    let delete = merge_query(
        "MERGE INTO users u USING orders o ON u.id = o.user_id \
         WHEN MATCHED THEN DELETE",
    );
    assert!(matches!(
        delete.whens[0].action,
        rusty_planner::MergeActionPlan::Delete
    ));

    let nothing = merge_query(
        "MERGE INTO users u USING orders o ON u.id = o.user_id \
         WHEN MATCHED THEN DO NOTHING",
    );
    assert!(matches!(
        nothing.whens[0].action,
        rusty_planner::MergeActionPlan::DoNothing
    ));
}

#[test]
fn merge_insert_action_is_planned() {
    let query = merge_query(
        "MERGE INTO users u USING orders o ON u.id = o.user_id \
         WHEN NOT MATCHED THEN INSERT (id, name) VALUES (o.user_id, 'x')",
    );
    let rusty_planner::MergeActionPlan::Insert { columns, values } = &query.whens[0].action else {
        panic!("expected INSERT action");
    };
    assert_eq!(columns.len(), 2);
    assert_eq!(values.len(), 2);
}

#[test]
fn merge_keeps_per_when_conditions() {
    let query = merge_query(
        "MERGE INTO users u USING orders o ON u.id = o.user_id \
         WHEN MATCHED AND o.total > 10 THEN DELETE",
    );
    assert!(query.whens[0].condition.is_some());
}

#[test]
fn merge_rejects_unknown_target_column() {
    let err = error(
        "MERGE INTO users u USING orders o ON u.id = o.user_id \
         WHEN MATCHED THEN UPDATE SET nope = 1",
    );
    assert_eq!(err.code(), "42703");
}

#[test]
fn explain_golden_merge() {
    let plan = plan(
        "MERGE INTO users u USING orders o ON u.id = o.user_id \
         WHEN MATCHED THEN UPDATE SET name = 'x'",
    );
    let expected = "\
Merge on users  (cost=20.00..25045.00 rows=1000 width=37)
  Merge Cond: (u.id = o.user_id)
  ->  Nested Loop  (cost=20.00..25032.50 rows=1000 width=61)
        Join Filter: (u.id = o.user_id)
        ->  Seq Scan on users u  (cost=10.00..22.50 rows=1000 width=61)
        ->  Seq Scan on orders o  (cost=10.00..22.50 rows=1000 width=48)
";
    assert_eq!(explain(&plan), expected);
}

#[test]
fn merge_renders_in_explain() {
    let text = explain(&plan(
        "MERGE INTO users u USING orders o ON u.id = o.user_id \
         WHEN MATCHED THEN UPDATE SET name = 'x'",
    ));
    assert!(text.contains("Merge on users"), "{text}");
    assert!(text.contains("Merge Cond:"), "{text}");
}

#[test]
fn single_reference_cte_is_inlined() {
    let plan = plan("WITH c AS (SELECT id FROM users) SELECT * FROM c");
    assert_eq!(count_nodes(&plan, "CTE Scan"), 0);
    assert!(has_node(&plan, "Subquery Scan"));
}

#[test]
fn multiply_referenced_cte_is_materialized() {
    let plan = plan("WITH c AS (SELECT id FROM users) SELECT * FROM c a, c b");
    assert_eq!(count_nodes(&plan, "CTE Scan"), 2);
}

#[test]
fn explicit_materialized_hint_wins() {
    let plan = plan("WITH c AS MATERIALIZED (SELECT id FROM users) SELECT * FROM c");
    assert_eq!(count_nodes(&plan, "CTE Scan"), 1);
}

#[test]
fn explicit_not_materialized_hint_wins() {
    let plan = plan("WITH c AS NOT MATERIALIZED (SELECT id FROM users) SELECT * FROM c a, c b");
    assert_eq!(count_nodes(&plan, "CTE Scan"), 0);
}

#[test]
fn recursive_cte_plans_a_recursive_union() {
    let plan = plan(
        "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 5) \
         SELECT * FROM t",
    );
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::RecursiveUnion(_)
    )));
    assert!(plan_contains(&plan, |node| matches!(
        node,
        Plan::WorkTableScan(_)
    )));
}

#[test]
fn recursive_cte_has_a_depth_guard() {
    let plan = plan(
        "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 5) \
         SELECT * FROM t",
    );
    let recursive =
        find_node(&plan, |node| matches!(node, Plan::RecursiveUnion(_))).expect("recursive union");
    let Plan::RecursiveUnion(recursive) = recursive else {
        unreachable!()
    };
    assert_eq!(
        recursive.max_depth,
        rusty_planner::plan::DEFAULT_RECURSION_DEPTH
    );
    assert!(recursive.max_depth > 0);
}

#[test]
fn cte_column_aliases_resolve() {
    let plan = plan("WITH c(x) AS (SELECT id FROM users) SELECT x FROM c");
    let text = explain(&plan);
    assert!(text.contains("c.x"), "{text}");
}

#[test]
fn rows_frame_descriptor() {
    let plan = plan(
        "SELECT sum(id) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM users",
    );
    let window = find_node(&plan, |node| matches!(node, Plan::WindowAgg(_))).expect("window");
    let Plan::WindowAgg(window) = window else {
        unreachable!()
    };
    let descriptor = &window.functions[0].frame_descriptor;
    assert_eq!(descriptor.mode, rusty_planner::WindowFrameMode::Rows);
    assert_eq!(
        descriptor.start.kind,
        rusty_planner::query::FrameBoundKind::Preceding
    );
    assert_eq!(
        descriptor.end.kind,
        rusty_planner::query::FrameBoundKind::Following
    );
    assert_eq!(descriptor.peers, rusty_planner::query::PeerDetection::None);
}

#[test]
fn range_frame_uses_peer_detection() {
    let plan = plan(
        "SELECT sum(id) OVER (ORDER BY id RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM users",
    );
    let window = find_node(&plan, |node| matches!(node, Plan::WindowAgg(_))).expect("window");
    let Plan::WindowAgg(window) = window else {
        unreachable!()
    };
    assert_eq!(
        window.functions[0].frame_descriptor.peers,
        rusty_planner::query::PeerDetection::RangePeers
    );
}

#[test]
fn groups_frame_uses_group_peers_and_exclusion() {
    let plan = plan(
        "SELECT sum(id) OVER (ORDER BY id GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW EXCLUDE TIES) FROM users",
    );
    let window = find_node(&plan, |node| matches!(node, Plan::WindowAgg(_))).expect("window");
    let Plan::WindowAgg(window) = window else {
        unreachable!()
    };
    let descriptor = &window.functions[0].frame_descriptor;
    assert_eq!(
        descriptor.peers,
        rusty_planner::query::PeerDetection::GroupsPeers
    );
    assert_eq!(
        descriptor.exclusion,
        rusty_planner::WindowFrameExclusion::Ties
    );
}

#[test]
fn calibration_model_round_trips_through_text() {
    let mut model = CostModel::new();
    model.seq_page_cost = 1.5;
    model.random_page_cost = 3.25;
    model.cpu_tuple_cost = 0.02;
    model.max_parallel_workers_per_gather = 3;
    model.enable_mergejoin = false;
    let text = model.to_text();
    let parsed = CostModel::from_text(&text).expect("parse");
    assert_eq!(parsed, model);
}

#[test]
fn calibration_text_parser_rejects_bad_numbers() {
    assert!(CostModel::from_text("seq_page_cost = nope").is_none());
    let model = CostModel::from_text("# comment\nunknown_key = 1\n").unwrap();
    assert_eq!(model, CostModel::new());
}

#[test]
fn benchmark_points_can_be_collected_from_metrics() {
    let point = rusty_planner::BenchmarkPoint {
        seq_pages: 3.0,
        random_pages: 4.0,
        tuples: 5.0,
        measured_cost: 6.0,
    };
    let metrics = rusty_planner::BenchmarkPoints::from_metrics(&[&point]);
    assert_eq!(metrics.points.len(), 1);
    assert_eq!(metrics.points[0], point);
}

#[test]
fn analyze_create_schema_basic() {
    let query = analyze("CREATE SCHEMA myschema").unwrap();
    let Query::CreateSchema(schema) = query else {
        panic!("expected CREATE SCHEMA");
    };
    assert_eq!(schema.name, "myschema");
    assert!(!schema.if_not_exists);
    assert_eq!(schema.authorization, None);
}

#[test]
fn analyze_create_schema_if_not_exists_auth() {
    let query = analyze("CREATE SCHEMA IF NOT EXISTS myschema AUTHORIZATION alice").unwrap();
    let Query::CreateSchema(schema) = query else {
        panic!("expected CREATE SCHEMA");
    };
    assert!(schema.if_not_exists);
    assert_eq!(schema.authorization.as_deref(), Some("alice"));
}

#[test]
fn analyze_create_view_basic() {
    let query =
        analyze("CREATE VIEW active_users AS SELECT id, name FROM users WHERE active").unwrap();
    let Query::CreateView(ref view) = query else {
        panic!("expected CREATE VIEW");
    };
    assert_eq!(view.name, "active_users");
    assert_eq!(view.namespace_name, "public");
    assert_eq!(view.query.target_list.len(), 2);

    let catalog = test_catalog();
    let plan = plan_query(&query, &catalog).unwrap();
    let Plan::CreateView(plan) = plan else {
        panic!("expected CreateView plan");
    };
    assert_eq!(plan.name, "active_users");
}

#[test]
fn analyze_create_view_column_count_mismatch() {
    let err = error("CREATE VIEW v(a, b, c) AS SELECT id, name FROM users");
    assert!(matches!(err, PlannerError::InvalidColumnReference { .. }));
}

#[test]
fn plan_create_index_basic() {
    let catalog = test_catalog();
    let query =
        analyze_statement(&catalog, "CREATE INDEX users_name_idx ON users (name)").unwrap();
    let plan = plan_query(&query, &catalog).unwrap();
    let Plan::CreateIndex(index) = plan else {
        panic!("expected CreateIndex plan");
    };
    assert_eq!(index.name, "users_name_idx");
    assert_eq!(index.relation_name, "users");
    assert_eq!(index.columns, vec!["name".to_owned()]);
    assert!(!index.unique);
    assert!(!index.has_predicate);
}

#[test]
fn plan_create_index_with_predicate() {
    let catalog = test_catalog();
    let query = analyze_statement(
        &catalog,
        "CREATE UNIQUE INDEX users_active_idx ON users (id) WHERE active",
    )
    .unwrap();
    let plan = plan_query(&query, &catalog).unwrap();
    let Plan::CreateIndex(index) = plan else {
        panic!("expected CreateIndex plan");
    };
    assert!(index.unique);
    assert!(index.has_predicate);
}

#[test]
fn create_index_unsupported_include() {
    let err = error("CREATE INDEX idx ON users (id) INCLUDE (name)");
    assert!(matches!(err, PlannerError::Unsupported { .. }));
}

#[test]
fn analyze_drop_table_and_view() {
    let mut catalog = test_catalog();
    let view_rel = catalog
        .create_relation(PUBLIC_NAMESPACE, "v1", RelKind::View, BOOTSTRAP_SUPERUSER)
        .unwrap();

    let query = analyze_statement(&catalog, "DROP TABLE users").unwrap();
    let Query::DropObject(drop) = query else {
        panic!("expected DROP");
    };
    assert_eq!(drop.kind, rusty_planner::DropObjectKind::Table);
    assert_eq!(drop.names[0].name, "users");

    let query = analyze_statement(&catalog, "DROP VIEW v1").unwrap();
    let Query::DropObject(drop) = query else {
        panic!("expected DROP");
    };
    assert_eq!(drop.kind, rusty_planner::DropObjectKind::View);
    assert_eq!(drop.names[0].oid, Some(view_rel));

    let err = analyze_statement(&catalog, "DROP VIEW users").unwrap_err();
    assert_eq!(err.sqlstate(), rusty_planner::SqlState::WrongObjectType);
}

#[test]
fn analyze_drop_if_exists_missing() {
    let catalog = test_catalog();
    let query = analyze_statement(&catalog, "DROP TABLE IF EXISTS no_such_table").unwrap();
    let Query::DropObject(drop) = query else {
        panic!("expected DROP");
    };
    assert!(drop.if_exists);
    assert_eq!(drop.names[0].oid, None);
}

#[test]
fn analyze_drop_schema() {
    let catalog = test_catalog();
    let query = analyze_statement(&catalog, "DROP SCHEMA public").unwrap();
    let Query::DropObject(drop) = query else {
        panic!("expected DROP");
    };
    assert_eq!(drop.kind, rusty_planner::DropObjectKind::Schema);

    let err = analyze_statement(&catalog, "DROP SCHEMA no_such_schema").unwrap_err();
    assert_eq!(err.sqlstate(), rusty_planner::SqlState::UndefinedObject);
}

#[test]
fn analyze_truncate_basic() {
    let catalog = test_catalog();
    let query =
        analyze_statement(&catalog, "TRUNCATE users, orders RESTART IDENTITY CASCADE").unwrap();
    let Query::Truncate(ref truncate) = query else {
        panic!("expected TRUNCATE");
    };
    assert_eq!(truncate.targets.len(), 2);
    assert!(truncate.cascade);
    assert_eq!(truncate.restart_identity, Some(true));

    let plan = plan_query(&query, &catalog).unwrap();
    let Plan::Truncate(plan) = plan else {
        panic!("expected truncate plan");
    };
    assert_eq!(
        plan.relation_names,
        vec!["users".to_owned(), "orders".to_owned()]
    );
}

#[test]
fn truncate_only_unsupported() {
    let err = error("TRUNCATE ONLY users");
    assert!(matches!(err, PlannerError::Unsupported { .. }));
}

#[test]
fn analyze_create_sequence_basic() {
    let query = analyze("CREATE SEQUENCE public.myseq").unwrap();
    let Query::CreateSequence(seq) = query else {
        panic!("expected CREATE SEQUENCE");
    };
    assert_eq!(seq.name, "myseq");
    assert_eq!(seq.namespace_name, "public");
    assert!(!seq.if_not_exists);
    assert!(!seq.temporary);
}

#[test]
fn plan_create_sequence_basic() {
    let catalog = test_catalog();
    let query = analyze_statement(&catalog, "CREATE SEQUENCE IF NOT EXISTS public.myseq").unwrap();
    let plan = plan_query(&query, &catalog).unwrap();
    let Plan::CreateSequence(seq) = plan else {
        panic!("expected CreateSequence plan");
    };
    assert_eq!(seq.name, "myseq");
    assert_eq!(seq.namespace_name, "public");
    assert!(seq.if_not_exists);
}

#[test]
fn create_sequence_options_unsupported() {
    let err = error("CREATE SEQUENCE myseq START 10");
    assert!(matches!(err, PlannerError::Unsupported { .. }));
}

#[test]
fn analyze_create_type_enum_basic() {
    let query = analyze("CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')").unwrap();
    let Query::CreateType(ty) = query else {
        panic!("expected CREATE TYPE");
    };
    assert_eq!(ty.name, "mood");
    assert_eq!(ty.namespace_name, "public");
    assert_eq!(ty.labels, vec!["sad".to_owned(), "ok".to_owned(), "happy".to_owned()]);
}

#[test]
fn plan_create_type_enum_basic() {
    let catalog = test_catalog();
    let query = analyze_statement(&catalog, "CREATE TYPE public.mood AS ENUM ('sad')").unwrap();
    let plan = plan_query(&query, &catalog).unwrap();
    let Plan::CreateType(ty) = plan else {
        panic!("expected CreateType plan");
    };
    assert_eq!(ty.name, "mood");
    assert_eq!(ty.labels, vec!["sad".to_owned()]);
}

#[test]
fn create_type_non_enum_unsupported() {
    let err = error("CREATE TYPE mytype");
    assert!(matches!(err, PlannerError::Unsupported { .. }));
}

#[test]
fn analyze_create_domain_basic() {
    let query = analyze("CREATE DOMAIN mydom AS integer").unwrap();
    let Query::CreateDomain(domain) = query else {
        panic!("expected CREATE DOMAIN");
    };
    assert_eq!(domain.name, "mydom");
    assert_eq!(domain.namespace_name, "public");
    assert_eq!(domain.base_type_oid, 23);
}

#[test]
fn plan_create_domain_basic() {
    let catalog = test_catalog();
    let query = analyze_statement(&catalog, "CREATE DOMAIN public.mydom AS text").unwrap();
    let plan = plan_query(&query, &catalog).unwrap();
    let Plan::CreateDomain(domain) = plan else {
        panic!("expected CreateDomain plan");
    };
    assert_eq!(domain.name, "mydom");
    assert_eq!(domain.namespace_name, "public");
    assert_eq!(domain.base_type_oid, 25);
}

#[test]
fn create_domain_constraint_unsupported() {
    let err = error("CREATE DOMAIN mydom AS int CHECK (VALUE > 0)");
    assert!(matches!(err, PlannerError::Unsupported { .. }));
}

#[test]
fn analyze_drop_sequence_if_exists() {
    let query = analyze("DROP SEQUENCE IF EXISTS public.myseq CASCADE").unwrap();
    let Query::DropObject(drop) = query else {
        panic!("expected DROP");
    };
    assert_eq!(drop.kind, rusty_planner::DropObjectKind::Sequence);
    assert!(drop.if_exists);
    assert!(drop.cascade);
    assert_eq!(drop.names[0].name, "public.myseq");
    assert_eq!(drop.names[0].oid, None);
}

#[test]
fn plan_drop_type_if_exists() {
    let catalog = test_catalog();
    let query = analyze_statement(&catalog, "DROP TYPE IF EXISTS public.mood").unwrap();
    let plan = plan_query(&query, &catalog).unwrap();
    let Plan::DropObject(drop) = plan else {
        panic!("expected DropObject plan");
    };
    assert_eq!(drop.kind, rusty_planner::DropObjectKind::Type);
    assert!(drop.if_exists);
    assert_eq!(drop.names, vec!["public.mood".to_owned()]);
}

#[test]
fn plan_drop_domain_if_exists() {
    let catalog = test_catalog();
    let query = analyze_statement(&catalog, "DROP DOMAIN IF EXISTS public.mydom RESTRICT").unwrap();
    let plan = plan_query(&query, &catalog).unwrap();
    let Plan::DropObject(drop) = plan else {
        panic!("expected DropObject plan");
    };
    assert_eq!(drop.kind, rusty_planner::DropObjectKind::Domain);
    assert!(!drop.cascade);
    assert_eq!(drop.names, vec!["public.mydom".to_owned()]);
}
