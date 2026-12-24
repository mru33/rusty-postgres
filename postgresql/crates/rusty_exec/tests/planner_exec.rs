use rusty_catalog::{BOOTSTRAP_SUPERUSER, Catalog, Oid, PUBLIC_NAMESPACE, RelKind};
use rusty_exec::{Batch, Executor, InMemoryTable};
use rusty_planner::{analyze_statement, plan_query};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_INT4, OID_TEXT};

fn add_table(catalog: &mut Catalog, name: &str, cols: &[(&str, u32)]) -> Oid {
    let relation = catalog
        .create_relation(PUBLIC_NAMESPACE, name, RelKind::Table, BOOTSTRAP_SUPERUSER)
        .unwrap();
    for (i, (c, t)) in cols.iter().enumerate() {
        catalog
            .add_attribute(
                relation,
                rusty_catalog::Attribute::new(*c, Oid::new(*t), (i + 1) as i16).unwrap(),
            )
            .unwrap();
    }
    relation
}
fn run(catalog: &Catalog, sql: &str) -> Vec<Vec<Datum>> {
    let q = analyze_statement(catalog, sql).unwrap();
    let p = plan_query(&q, catalog).unwrap();
    let mut ex = Executor::new();
    let a = catalog.relation("a").unwrap().oid;
    let b = catalog.relation("b").unwrap().oid;
    ex.add_in_memory_table(
        a,
        InMemoryTable::from_rows(
            vec![
                rusty_planner::plan::PlanColumn::new("y", OID_INT4),
                rusty_planner::plan::PlanColumn::new("x", OID_INT4),
                rusty_planner::plan::PlanColumn::new("a1", OID_TEXT),
            ],
            vec![
                vec![Datum::Int4(1), Datum::Int4(10), Datum::Text("a".into())],
                vec![Datum::Int4(2), Datum::Int4(20), Datum::Text("b".into())],
            ],
        )
        .unwrap(),
    );
    ex.add_in_memory_table(
        b,
        InMemoryTable::from_rows(
            vec![
                rusty_planner::plan::PlanColumn::new("x", OID_INT4),
                rusty_planner::plan::PlanColumn::new("z", OID_INT4),
                rusty_planner::plan::PlanColumn::new("b1", OID_TEXT),
            ],
            vec![
                vec![Datum::Int4(10), Datum::Int4(100), Datum::Text("x".into())],
                vec![Datum::Int4(30), Datum::Int4(300), Datum::Text("z".into())],
            ],
        )
        .unwrap(),
    );
    let out = ex.execute(&p).unwrap();
    out.iter().flat_map(Batch::rows).collect()
}
fn catalog() -> Catalog {
    let mut c = Catalog::bootstrap().unwrap();
    add_table(
        &mut c,
        "a",
        &[("y", OID_INT4), ("x", OID_INT4), ("a1", OID_TEXT)],
    );
    add_table(
        &mut c,
        "b",
        &[("x", OID_INT4), ("z", OID_INT4), ("b1", OID_TEXT)],
    );
    c
}

#[test]
fn exec_lateral() {
    let c = catalog();
    let rows = run(
        &c,
        "SELECT a.y, s.z FROM a, LATERAL (SELECT b.z FROM b WHERE b.x = a.x) s ORDER BY a.y",
    );
    assert_eq!(rows, vec![vec![Datum::Int4(1), Datum::Int4(100)]]);
    let rows = run(
        &c,
        "SELECT a.y, s.z FROM a LEFT JOIN LATERAL (SELECT b.z FROM b WHERE b.x = a.x) s ON true ORDER BY a.y",
    );
    assert_eq!(
        rows,
        vec![
            vec![Datum::Int4(1), Datum::Int4(100)],
            vec![Datum::Int4(2), Datum::Null]
        ]
    );
}

#[test]
fn exec_using_star() {
    let c = catalog();
    let rows = run(&c, "SELECT * FROM a JOIN b USING (x)");
    assert_eq!(
        rows,
        vec![vec![
            Datum::Int4(10),
            Datum::Int4(1),
            Datum::Text("a".into()),
            Datum::Int4(100),
            Datum::Text("x".into())
        ]]
    );
}

#[test]
fn exec_values() {
    let c = catalog();
    let rows = run(&c, "VALUES (1, 'a'), (2, 'b') ORDER BY 1 DESC");
    assert_eq!(
        rows,
        vec![
            vec![Datum::Int4(2), Datum::Text("b".into())],
            vec![Datum::Int4(1), Datum::Text("a".into())]
        ]
    );
    let rows = run(
        &c,
        "SELECT v.a, v.b FROM (VALUES (1, 'a'), (2, 'b')) AS v(a, b) WHERE v.a = 2",
    );
    assert_eq!(rows, vec![vec![Datum::Int4(2), Datum::Text("b".into())]]);
}

#[test]
fn exec_ordered_set_desc() {
    let mut c = catalog();
    add_table(&mut c, "v", &[("n", OID_INT4)]);
    let query = analyze_statement(&c, "SELECT percentile_cont(0.25) WITHIN GROUP (ORDER BY n DESC) FROM (VALUES (1), (2), (3), (4), (10)) v(n)").unwrap();
    let p = plan_query(&query, &c).unwrap();
    let ex = Executor::new();
    let batches = ex.execute(&p).unwrap();
    let rows: Vec<Vec<Datum>> = batches.iter().flat_map(Batch::rows).collect();
    assert_eq!(rows, vec![vec![Datum::Float8(4.0)]]);
}
