//! Tests for CTAS, SELECT INTO, materialized views, table actions, extensions,
//! EXPLAIN options, GROUPING and inline COPY data.

use rusty_sql::ast::*;
use rusty_sql::{deparse_statement, parse_sql, roundtrip_ok};

fn parse_one(sql: &str) -> Statement {
    let mut statements = parse_sql(sql).expect("statement should parse");
    assert_eq!(statements.len(), 1, "expected exactly one statement");
    statements.remove(0)
}

fn roundtrip(sql: &str) {
    let statement = parse_one(sql);
    let deparsed = deparse_statement(&statement);
    assert!(
        roundtrip_ok(&statement),
        "round trip failed for {sql:?}\ndeparsed as {deparsed:?}"
    );
}

fn simple(sql: &str) -> SimpleSelect {
    match parse_one(sql) {
        Statement::Select(select) => match select.body {
            SelectBody::Simple(body) => *body,
            other => panic!("expected simple select, got {other:?}"),
        },
        other => panic!("expected SELECT, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// CTAS / SELECT INTO / materialized views
// ---------------------------------------------------------------------------

#[test]
fn create_table_as_with_columns() {
    let statement =
        parse_one("CREATE TEMP TABLE IF NOT EXISTS t (a, b) AS SELECT 1, 2 WITH NO DATA");
    let create = match statement {
        Statement::CreateTableAs(create) => create,
        other => panic!("expected CREATE TABLE AS, got {other:?}"),
    };
    assert!(create.temporary);
    assert!(create.if_not_exists);
    assert_eq!(create.columns.len(), 2);
    assert_eq!(create.with_data, Some(false));
    roundtrip("CREATE TEMP TABLE IF NOT EXISTS t (a, b) AS SELECT 1, 2 WITH NO DATA");
}

#[test]
fn create_table_as_without_columns() {
    let create = match parse_one("CREATE TABLE t AS SELECT 1") {
        Statement::CreateTableAs(create) => create,
        other => panic!("expected CREATE TABLE AS, got {other:?}"),
    };
    assert!(create.columns.is_empty());
    assert_eq!(create.with_data, None);
    roundtrip("CREATE TABLE t AS SELECT 1");
}

#[test]
fn select_into_table() {
    let select = simple("SELECT a, b INTO TEMP t FROM u WHERE a > 0");
    let into = select.into.expect("into clause");
    assert!(into.temporary);
    assert_eq!(into.table.parts.len(), 1);
    roundtrip("SELECT a, b INTO TEMP t FROM u WHERE a > 0");
}

#[test]
fn create_materialized_view() {
    let create = match parse_one(
        "CREATE MATERIALIZED VIEW IF NOT EXISTS mv (a) USING heap \
         WITH (fillfactor = 70) TABLESPACE ts AS SELECT 1 WITH DATA",
    ) {
        Statement::CreateMaterializedView(create) => create,
        other => panic!("expected CREATE MATERIALIZED VIEW, got {other:?}"),
    };
    assert!(create.if_not_exists);
    assert_eq!(create.columns.len(), 1);
    assert_eq!(create.using.as_ref().map(Ident::as_str), Some("heap"));
    assert_eq!(create.storage_parameters.len(), 1);
    assert!(create.tablespace.is_some());
    assert_eq!(create.with_data, Some(true));
    roundtrip(
        "CREATE MATERIALIZED VIEW IF NOT EXISTS mv (a) USING heap \
         WITH (fillfactor = 70) TABLESPACE ts AS SELECT 1 WITH DATA",
    );
}

// ---------------------------------------------------------------------------
// ALTER TABLE actions
// ---------------------------------------------------------------------------

#[test]
fn alter_table_defaults_and_not_null() {
    let alter = match parse_one(
        "ALTER TABLE t ALTER COLUMN a SET DEFAULT 1, ALTER b DROP DEFAULT, \
         ALTER c SET NOT NULL, ALTER d DROP NOT NULL",
    ) {
        Statement::AlterTable(alter) => alter,
        other => panic!("expected ALTER TABLE, got {other:?}"),
    };
    assert_eq!(alter.actions.len(), 4);
    assert!(matches!(
        alter.actions[0],
        AlterTableAction::SetDefault { .. }
    ));
    assert!(matches!(
        alter.actions[1],
        AlterTableAction::DropDefault { .. }
    ));
    assert!(matches!(
        alter.actions[2],
        AlterTableAction::SetNotNull { .. }
    ));
    assert!(matches!(
        alter.actions[3],
        AlterTableAction::DropNotNull { .. }
    ));
    roundtrip(
        "ALTER TABLE t ALTER COLUMN a SET DEFAULT 1, ALTER b DROP DEFAULT, \
         ALTER c SET NOT NULL, ALTER d DROP NOT NULL",
    );
}

#[test]
fn alter_table_column_type_with_using() {
    let alter = match parse_one("ALTER TABLE t ALTER COLUMN a TYPE bigint USING a::bigint") {
        Statement::AlterTable(alter) => alter,
        other => panic!("expected ALTER TABLE, got {other:?}"),
    };
    match &alter.actions[0] {
        AlterTableAction::AlterColumnType { using, .. } => assert!(using.is_some()),
        other => panic!("expected ALTER COLUMN TYPE, got {other:?}"),
    }
    roundtrip("ALTER TABLE t ALTER COLUMN a TYPE bigint USING a::bigint");
}

#[test]
fn alter_table_add_constraints() {
    let alter = match parse_one(
        "ALTER TABLE t ADD CONSTRAINT c CHECK (a > 0), ADD PRIMARY KEY (a), \
         ADD UNIQUE (b), ADD FOREIGN KEY (c) REFERENCES u (id)",
    ) {
        Statement::AlterTable(alter) => alter,
        other => panic!("expected ALTER TABLE, got {other:?}"),
    };
    assert_eq!(alter.actions.len(), 4);
    assert!(
        alter
            .actions
            .iter()
            .all(|action| matches!(action, AlterTableAction::AddConstraint(_)))
    );
    roundtrip(
        "ALTER TABLE t ADD CONSTRAINT c CHECK (a > 0), ADD PRIMARY KEY (a), \
         ADD UNIQUE (b), ADD FOREIGN KEY (c) REFERENCES u (id)",
    );
}

#[test]
fn alter_table_validate_and_owner() {
    let alter = match parse_one("ALTER TABLE t VALIDATE CONSTRAINT c, OWNER TO app") {
        Statement::AlterTable(alter) => alter,
        other => panic!("expected ALTER TABLE, got {other:?}"),
    };
    assert!(matches!(
        alter.actions[0],
        AlterTableAction::ValidateConstraint { .. }
    ));
    assert!(matches!(alter.actions[1], AlterTableAction::OwnerTo(_)));
    roundtrip("ALTER TABLE t VALIDATE CONSTRAINT c, OWNER TO app");
}

// ---------------------------------------------------------------------------
// Extensions
// ---------------------------------------------------------------------------

#[test]
fn create_extension_full() {
    let create = match parse_one(
        "CREATE EXTENSION IF NOT EXISTS hstore WITH SCHEMA public VERSION '1.4' CASCADE",
    ) {
        Statement::CreateExtension(create) => create,
        other => panic!("expected CREATE EXTENSION, got {other:?}"),
    };
    assert!(create.if_not_exists);
    assert!(create.schema.is_some());
    assert_eq!(create.version.as_deref(), Some("1.4"));
    assert!(create.cascade);
    roundtrip("CREATE EXTENSION IF NOT EXISTS hstore WITH SCHEMA public VERSION '1.4' CASCADE");
}

#[test]
fn alter_extension_update_and_schema() {
    let update = match parse_one("ALTER EXTENSION hstore UPDATE TO '1.5'") {
        Statement::AlterExtension(alter) => alter,
        other => panic!("expected ALTER EXTENSION, got {other:?}"),
    };
    assert!(matches!(
        update.action,
        AlterExtensionAction::Update(Some(_))
    ));
    roundtrip("ALTER EXTENSION hstore UPDATE TO '1.5'");
    roundtrip("ALTER EXTENSION hstore SET SCHEMA s");
}

#[test]
fn drop_extension() {
    let drop = match parse_one("DROP EXTENSION IF EXISTS hstore CASCADE") {
        Statement::Drop(drop) => drop,
        other => panic!("expected DROP, got {other:?}"),
    };
    assert_eq!(drop.object_type, DropObjectType::Extension);
    roundtrip("DROP EXTENSION IF EXISTS hstore CASCADE");
}

// ---------------------------------------------------------------------------
// EXPLAIN options
// ---------------------------------------------------------------------------

#[test]
fn explain_all_option_names() {
    let explain = match parse_one(
        "EXPLAIN (ANALYZE, VERBOSE, COSTS false, BUFFERS, WAL, TIMING false, \
         SUMMARY, FORMAT JSON) SELECT 1",
    ) {
        Statement::Explain(explain) => explain,
        other => panic!("expected EXPLAIN, got {other:?}"),
    };
    let names: Vec<_> = explain
        .options
        .iter()
        .map(|option| option.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "ANALYZE", "VERBOSE", "COSTS", "BUFFERS", "WAL", "TIMING", "SUMMARY", "FORMAT"
        ]
    );
    assert!(explain.analyze);
    assert!(explain.verbose);
    roundtrip(
        "EXPLAIN (ANALYZE, VERBOSE, COSTS false, BUFFERS, WAL, TIMING false, \
         SUMMARY, FORMAT JSON) SELECT 1",
    );
}

#[test]
fn explain_formats() {
    for format in ["TEXT", "JSON", "XML", "YAML"] {
        roundtrip(&format!("EXPLAIN (FORMAT {format}) SELECT 1"));
    }
}

#[test]
fn explain_malformed_option() {
    let error = parse_sql("EXPLAIN (, FORMAT) SELECT 1").expect_err("must fail");
    assert_eq!(error.near, ",");
}

// ---------------------------------------------------------------------------
// GROUPING
// ---------------------------------------------------------------------------

#[test]
fn grouping_in_select_and_having() {
    let select =
        simple("SELECT GROUPING(a, b) FROM t GROUP BY ROLLUP (a, b) HAVING GROUPING(a) = 0");
    match &select.targets[0].kind {
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Grouping(args),
            ..
        }) => assert_eq!(args.len(), 2),
        other => panic!("expected GROUPING, got {other:?}"),
    }
    let having = select.having.expect("having");
    assert!(matches!(having.kind, ExprKind::Binary { .. }));
    roundtrip("SELECT GROUPING(a, b) FROM t GROUP BY ROLLUP (a, b) HAVING GROUPING(a) = 0");
}

// ---------------------------------------------------------------------------
// Inline COPY data
// ---------------------------------------------------------------------------

#[test]
fn copy_inline_data() {
    let sql = "COPY t (a, b) FROM STDIN;\n1\tx\n2\ty\n\\.\n";
    let copy = match parse_one(sql) {
        Statement::Copy(copy) => copy,
        other => panic!("expected COPY, got {other:?}"),
    };
    assert_eq!(copy.data.as_deref(), Some("1\tx\n2\ty\n"));
    assert!(roundtrip_ok(&parse_one(sql)));
    let text = deparse_statement(&parse_one(sql));
    assert!(text.contains("1\tx\n2\ty\n\\."), "{text:?}");
    let reparsed = match parse_one(&text) {
        Statement::Copy(copy) => copy,
        other => panic!("expected COPY, got {other:?}"),
    };
    assert_eq!(reparsed.data, copy.data);
}

#[test]
fn copy_inline_data_empty() {
    let copy = match parse_one("COPY t FROM STDIN;\n\\.\n") {
        Statement::Copy(copy) => copy,
        other => panic!("expected COPY, got {other:?}"),
    };
    assert_eq!(copy.data.as_deref(), Some(""));
}

#[test]
fn copy_inline_data_with_suffix_keeps_spans() {
    let sql = "COPY t FROM STDIN;\n1\n\\.\nSELECT 1";
    let statements = parse_sql(sql).expect("parse");
    assert_eq!(statements.len(), 2);
    match &statements[0] {
        Statement::Copy(copy) => assert_eq!(copy.data.as_deref(), Some("1\n")),
        other => panic!("expected COPY, got {other:?}"),
    }
    let select = match &statements[1] {
        Statement::Select(select) => select,
        other => panic!("expected SELECT, got {other:?}"),
    };
    assert_eq!(
        select.span.start,
        sql.find("SELECT").expect("select position")
    );
}

#[test]
fn copy_inline_data_with_options() {
    let copy = match parse_one("COPY t FROM STDIN WITH (FORMAT csv);\na,b\n\\.\n") {
        Statement::Copy(copy) => copy,
        other => panic!("expected COPY, got {other:?}"),
    };
    assert_eq!(copy.options.len(), 1);
    assert_eq!(copy.data.as_deref(), Some("a,b\n"));
    roundtrip("COPY t FROM STDIN WITH (FORMAT csv);\na,b\n\\.\n");
}

#[test]
fn copy_inline_data_deparse_roundtrip() {
    roundtrip("COPY t FROM STDIN;\n1\t2\n\\.\n");
    let statements = parse_sql("COPY t FROM STDIN;\n1\n\\.\nSELECT 1").expect("parse");
    let text = rusty_sql::deparse_statements(&statements);
    let reparsed = parse_sql(&text).expect("reparse");
    assert_eq!(reparsed.len(), 2);
    match (&statements[0], &reparsed[0]) {
        (Statement::Copy(left), Statement::Copy(right)) => assert_eq!(left.data, right.data),
        other => panic!("expected COPY pair, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Deparse goldens and malformed variants
// ---------------------------------------------------------------------------

#[test]
fn new_forms_deparse_roundtrip() {
    for sql in [
        "CREATE TABLE t AS SELECT 1",
        "CREATE TEMP TABLE t (a, b) AS SELECT 1, 2 WITH NO DATA",
        "SELECT a INTO t FROM u",
        "CREATE MATERIALIZED VIEW mv AS SELECT 1",
        "ALTER TABLE t ALTER COLUMN a SET DEFAULT 1",
        "ALTER TABLE t ALTER COLUMN a TYPE bigint",
        "ALTER TABLE t ADD CONSTRAINT c CHECK (a > 0)",
        "ALTER TABLE t VALIDATE CONSTRAINT c",
        "CREATE EXTENSION hstore",
        "ALTER EXTENSION hstore UPDATE",
        "DROP EXTENSION hstore",
        "EXPLAIN (COSTS false, FORMAT XML) SELECT 1",
        "SELECT GROUPING(a) FROM t",
    ] {
        roundtrip(sql);
    }
}

#[test]
fn create_table_as_deparse_golden() {
    assert_eq!(
        deparse_statement(&parse_one("CREATE TABLE t AS SELECT 1")),
        "CREATE TABLE t AS SELECT 1"
    );
}

#[test]
fn select_into_deparse_golden() {
    assert_eq!(
        deparse_statement(&parse_one("SELECT a INTO t FROM u")),
        "SELECT a INTO t FROM u"
    );
}

#[test]
fn materialized_view_deparse_golden() {
    assert_eq!(
        deparse_statement(&parse_one("CREATE MATERIALIZED VIEW mv AS SELECT 1")),
        "CREATE MATERIALIZED VIEW mv AS SELECT 1"
    );
}

#[test]
fn extension_deparse_golden() {
    assert_eq!(
        deparse_statement(&parse_one("CREATE EXTENSION hstore")),
        "CREATE EXTENSION hstore"
    );
    assert_eq!(
        deparse_statement(&parse_one("ALTER EXTENSION hstore UPDATE")),
        "ALTER EXTENSION hstore UPDATE"
    );
}

#[test]
fn alter_table_actions_deparse_golden() {
    assert_eq!(
        deparse_statement(&parse_one("ALTER TABLE t ALTER a SET DEFAULT 1")),
        "ALTER TABLE t ALTER COLUMN a SET DEFAULT 1"
    );
    assert_eq!(
        deparse_statement(&parse_one("ALTER TABLE t ADD CHECK (a > 0)")),
        "ALTER TABLE t ADD CHECK (a > 0)"
    );
}

#[test]
fn grouping_deparse_golden() {
    assert_eq!(
        deparse_statement(&parse_one("SELECT GROUPING(a, b) FROM t")),
        "SELECT GROUPING(a, b) FROM t"
    );
}

#[test]
fn malformed_create_table_as() {
    let error = parse_sql("CREATE TABLE t (a, b) AS").expect_err("must fail");
    assert_eq!(error.near, "");
}

#[test]
fn malformed_alter_table_action() {
    let error = parse_sql("ALTER TABLE t ALTER COLUMN a SET").expect_err("must fail");
    assert_eq!(error.near, "");
}

#[test]
fn malformed_create_extension() {
    let error = parse_sql("CREATE EXTENSION").expect_err("must fail");
    assert_eq!(error.near, "");
}
