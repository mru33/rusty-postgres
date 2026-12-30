//! Integration tests for the extended grammar.

use rusty_sql::ast::*;
use rusty_sql::lexer::lex;
use rusty_sql::{Span, parse_sql};

fn parse_one(sql: &str) -> Statement {
    let mut statements = parse_sql(sql).expect("statement should parse");
    assert_eq!(statements.len(), 1, "expected exactly one statement");
    statements.remove(0)
}

fn select(sql: &str) -> SelectStmt {
    match parse_one(sql) {
        Statement::Select(select) => select,
        other => panic!("expected SELECT, got {other:?}"),
    }
}

fn simple(sql: &str) -> SimpleSelect {
    match select(sql).body {
        SelectBody::Simple(body) => *body,
        other => panic!("expected simple SELECT, got {other:?}"),
    }
}

fn function_call(item: &SelectItem) -> &FunctionCall {
    match &item.kind {
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Function(call),
            ..
        }) => call,
        other => panic!("expected function call, got {other:?}"),
    }
}

fn any_all(expr: &Expr) -> &AnyAllExpr {
    match &expr.kind {
        ExprKind::AnyAll(any_all) => any_all,
        other => panic!("expected ANY/ALL, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// WITH
// ---------------------------------------------------------------------------

#[test]
fn with_single_cte() {
    let sql = "WITH x AS (SELECT 1) SELECT * FROM x";
    let select = select(sql);
    let with = select.with.expect("WITH clause");
    assert!(!with.recursive);
    assert_eq!(with.ctes.len(), 1);
    assert_eq!(with.ctes[0].name.as_str(), "x");
    assert!(matches!(*with.ctes[0].query, Statement::Select(_)));
    assert_eq!(with.span.text(sql), "WITH x AS (SELECT 1)");
}

#[test]
fn with_recursive_multiple_ctes_and_column_lists() {
    let sql = "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM t), \
               u AS (SELECT 2) SELECT n FROM t";
    let select = select(sql);
    let with = select.with.expect("WITH clause");
    assert!(with.recursive);
    assert_eq!(with.ctes.len(), 2);
    assert_eq!(with.ctes[0].columns.len(), 1);
    assert_eq!(with.ctes[0].columns[0].as_str(), "n");
    assert!(with.ctes[1].columns.is_empty());
}

#[test]
fn with_materialized_ctes() {
    let select = select(
        "WITH x AS MATERIALIZED (SELECT 1), y AS NOT MATERIALIZED (SELECT 2) SELECT * FROM x",
    );
    let with = select.with.expect("WITH clause");
    assert_eq!(with.ctes[0].materialized, Some(true));
    assert_eq!(with.ctes[1].materialized, Some(false));
}

#[test]
fn with_attached_to_insert_update_delete() {
    let statements = parse_sql(
        "WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x; \
         WITH y AS (SELECT 1) UPDATE t SET a = 1; \
         WITH z AS (SELECT 1) DELETE FROM t",
    )
    .expect("parse");
    assert_eq!(statements.len(), 3);
    match &statements[0] {
        Statement::Insert(insert) => assert!(insert.with.is_some()),
        other => panic!("expected INSERT, got {other:?}"),
    }
    match &statements[1] {
        Statement::Update(update) => assert!(update.with.is_some()),
        other => panic!("expected UPDATE, got {other:?}"),
    }
    match &statements[2] {
        Statement::Delete(delete) => assert!(delete.with.is_some()),
        other => panic!("expected DELETE, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------

#[test]
fn window_over_empty_and_named() {
    let select =
        simple("SELECT sum(a) OVER () AS s, rank() OVER w FROM t WINDOW w AS (ORDER BY a)");
    let first = function_call(&select.targets[0]);
    match first.over.as_deref().expect("over") {
        WindowRef::Spec(spec) => {
            assert!(spec.base.is_none());
            assert!(spec.partition_by.is_empty());
            assert!(spec.order_by.is_empty());
            assert!(spec.frame.is_none());
        }
        other => panic!("expected window spec, got {other:?}"),
    }
    let second = function_call(&select.targets[1]);
    assert!(matches!(second.over.as_deref(), Some(WindowRef::Named(_))));
    assert_eq!(select.window.len(), 1);
    assert_eq!(select.window[0].name.as_str(), "w");
}

#[test]
fn window_partition_order_and_rows_frame() {
    let select = simple(
        "SELECT sum(a) OVER (PARTITION BY b ORDER BY c \
         ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t",
    );
    let call = function_call(&select.targets[0]);
    let WindowRef::Spec(spec) = call.over.as_deref().expect("over") else {
        panic!("expected window spec");
    };
    assert_eq!(spec.partition_by.len(), 1);
    assert_eq!(spec.order_by.len(), 1);
    let frame = spec.frame.as_ref().expect("frame");
    assert_eq!(frame.mode, FrameMode::Rows);
    assert!(matches!(frame.start, FrameBound::Preceding(_)));
    assert!(matches!(frame.end, Some(FrameBound::CurrentRow)));
}

#[test]
fn window_range_groups_and_exclude() {
    let select = simple(
        "SELECT sum(a) OVER (RANGE UNBOUNDED PRECEDING), \
         sum(b) OVER (GROUPS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING EXCLUDE TIES) FROM t",
    );
    let first = function_call(&select.targets[0]);
    let WindowRef::Spec(first_spec) = first.over.as_deref().expect("over") else {
        panic!("expected spec");
    };
    let first_frame = first_spec.frame.as_ref().expect("frame");
    assert_eq!(first_frame.mode, FrameMode::Range);
    assert_eq!(first_frame.start, FrameBound::UnboundedPreceding);
    assert!(first_frame.end.is_none());

    let second = function_call(&select.targets[1]);
    let WindowRef::Spec(second_spec) = second.over.as_deref().expect("over") else {
        panic!("expected spec");
    };
    let second_frame = second_spec.frame.as_ref().expect("frame");
    assert_eq!(second_frame.mode, FrameMode::Groups);
    assert_eq!(second_frame.start, FrameBound::CurrentRow);
    assert_eq!(second_frame.end, Some(FrameBound::UnboundedFollowing));
    assert_eq!(second_frame.exclusion, Some(FrameExclusion::Ties));
}

#[test]
fn window_base_name_and_following_bound() {
    let select = simple("SELECT sum(a) OVER (w ORDER BY b ROWS 2 FOLLOWING) FROM t");
    let call = function_call(&select.targets[0]);
    let WindowRef::Spec(spec) = call.over.as_deref().expect("over") else {
        panic!("expected spec");
    };
    assert_eq!(spec.base.as_ref().map(Ident::as_str), Some("w"));
    let frame = spec.frame.as_ref().expect("frame");
    assert!(matches!(frame.start, FrameBound::Following(_)));
}

// ---------------------------------------------------------------------------
// FROM clauses
// ---------------------------------------------------------------------------

#[test]
fn lateral_from_item() {
    let select = simple("SELECT * FROM t, LATERAL (SELECT t.a) AS s");
    assert_eq!(select.from.len(), 2);
    match &select.from[1].relation {
        FromRelation::Subquery { lateral, alias, .. } => {
            assert!(*lateral);
            assert!(alias.is_some());
        }
        other => panic!("expected LATERAL subquery, got {other:?}"),
    }
}

#[test]
fn natural_join_and_cross_join() {
    let select = simple("SELECT * FROM a NATURAL JOIN b CROSS JOIN c");
    let joins = &select.from[0].joins;
    assert_eq!(joins.len(), 2);
    assert!(joins[0].natural);
    assert_eq!(joins[0].kind, JoinKind::Inner);
    assert_eq!(joins[0].constraint, JoinConstraint::None);
    assert!(!joins[1].natural);
    assert_eq!(joins[1].kind, JoinKind::Cross);
}

#[test]
fn join_using_columns() {
    let select = simple("SELECT * FROM a JOIN b USING (x, y)");
    match &select.from[0].joins[0].constraint {
        JoinConstraint::Using(columns) => assert_eq!(columns.len(), 2),
        other => panic!("expected USING, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// GROUP BY
// ---------------------------------------------------------------------------

#[test]
fn grouping_sets_with_empty_set() {
    let select = simple("SELECT a, b FROM t GROUP BY GROUPING SETS ((a, b), (a), ())");
    assert_eq!(select.group_by.len(), 1);
    match &select.group_by[0].kind {
        GroupByItemKind::GroupingSets(items) => {
            assert_eq!(items.len(), 3);
            assert!(matches!(items[2].kind, GroupByItemKind::Empty));
        }
        other => panic!("expected GROUPING SETS, got {other:?}"),
    }
}

#[test]
fn rollup_and_cube() {
    let select = simple("SELECT a FROM t GROUP BY ROLLUP (a, b), CUBE (c)");
    assert_eq!(select.group_by.len(), 2);
    assert!(matches!(
        select.group_by[0].kind,
        GroupByItemKind::Rollup(_)
    ));
    assert!(matches!(select.group_by[1].kind, GroupByItemKind::Cube(_)));
}

#[test]
fn group_by_empty_parentheses() {
    let select = simple("SELECT a FROM t GROUP BY ()");
    assert_eq!(select.group_by.len(), 1);
    assert!(matches!(select.group_by[0].kind, GroupByItemKind::Empty));
}

// ---------------------------------------------------------------------------
// ANY / ALL / SOME
// ---------------------------------------------------------------------------

#[test]
fn any_all_keeps_left_operand() {
    let select = simple("SELECT a = ANY (ARRAY[1]), b <> ALL (SELECT 1), c = SOME (1) FROM t");
    let first = any_all(first_expr_of(&select, 0));
    assert!(matches!(
        &first.left.kind,
        ExprKind::ColumnRef(ColumnRef { parts }) if parts[0].as_str() == "a"
    ));
    assert!(matches!(first.right, AnyAllRight::Array(_)));

    let second = any_all(first_expr_of(&select, 1));
    assert!(matches!(
        &second.left.kind,
        ExprKind::ColumnRef(ColumnRef { parts }) if parts[0].as_str() == "b"
    ));
    assert_eq!(second.quantifier, Quantifier::All);
    assert!(matches!(second.right, AnyAllRight::Subquery(_)));

    let third = any_all(first_expr_of(&select, 2));
    assert_eq!(third.quantifier, Quantifier::Some);
}

fn first_expr_of(select: &SimpleSelect, index: usize) -> &Expr {
    match &select.targets[index].kind {
        SelectItemKind::Expr(expr) => expr,
        other => panic!("expected expression, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Literals
// ---------------------------------------------------------------------------

#[test]
fn interval_literals() {
    let select =
        simple("SELECT INTERVAL '1 day', INTERVAL '1' DAY TO SECOND(3), INTERVAL(2) '3.4'");
    let first = first_expr_of(&select, 0);
    match &first.kind {
        ExprKind::Interval(interval) => {
            assert_eq!(interval.value, "1 day");
            assert!(interval.fields.is_empty());
            assert!(interval.precision.is_none());
        }
        other => panic!("expected INTERVAL, got {other:?}"),
    }
    let second = first_expr_of(&select, 1);
    match &second.kind {
        ExprKind::Interval(interval) => {
            assert_eq!(interval.fields, vec!["DAY", "TO", "SECOND"]);
            assert!(interval.precision.is_some());
        }
        other => panic!("expected INTERVAL, got {other:?}"),
    }
    let third = first_expr_of(&select, 2);
    assert!(matches!(
        &third.kind,
        ExprKind::Interval(IntervalLiteral {
            precision: Some(_),
            ..
        })
    ));
}

#[test]
fn bit_and_hex_string_literals() {
    let select = simple("SELECT B'1010', X'deadbeef'");
    assert!(matches!(
        &select.targets[0].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Literal(Literal::BitString(value)),
            ..
        }) if value == "1010"
    ));
    assert!(matches!(
        &select.targets[1].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Literal(Literal::HexString(value)),
            ..
        }) if value == "deadbeef"
    ));
}

#[test]
fn unicode_string_escapes() {
    let select = simple(r"SELECT U&'d\0061t\+000061', U&'!0061!!' UESCAPE '!'");
    assert!(matches!(
        &select.targets[0].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Literal(Literal::String(value)),
            ..
        }) if value == "data"
    ));
    assert!(matches!(
        &select.targets[1].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Literal(Literal::String(value)),
            ..
        }) if value == "a!"
    ));
}

#[test]
fn numeric_underscores() {
    let select = simple("SELECT 1_000_000, 0xFF_FF, 1.5_0e1_0");
    for (index, expected) in ["1_000_000", "0xFF_FF", "1.5_0e1_0"].iter().enumerate() {
        match &select.targets[index].kind {
            SelectItemKind::Expr(Expr {
                kind: ExprKind::Literal(Literal::Number(value)),
                ..
            }) => assert_eq!(value, expected),
            other => panic!("expected number, got {other:?}"),
        }
    }
}

#[test]
fn typed_literals() {
    let select = simple(
        "SELECT DATE '2020-01-01', TIME '12:00', \
         TIMESTAMP WITH TIME ZONE '2020-01-01 00:00'",
    );
    let words: Vec<_> = select
        .targets
        .iter()
        .map(|item| match &item.kind {
            SelectItemKind::Expr(Expr {
                kind: ExprKind::TypedLiteral(literal),
                ..
            }) => literal.type_name.words.clone(),
            other => panic!("expected typed literal, got {other:?}"),
        })
        .collect();
    assert_eq!(words[0], vec!["date"]);
    assert_eq!(words[1], vec!["time"]);
    assert_eq!(words[2], vec!["timestamp", "with", "time", "zone"]);
}

// ---------------------------------------------------------------------------
// SELECT tail clauses
// ---------------------------------------------------------------------------

#[test]
fn fetch_first_rows_only() {
    let select = select("SELECT * FROM t ORDER BY a FETCH FIRST 5 ROWS ONLY");
    let fetch = select.fetch.expect("fetch");
    assert!(fetch.count.is_some());
    assert!(!fetch.with_ties);
    assert_eq!(select.order_by.len(), 1);
}

#[test]
fn fetch_next_row_with_ties() {
    let select = select("SELECT * FROM t FETCH NEXT ROW WITH TIES");
    let fetch = select.fetch.expect("fetch");
    assert!(fetch.count.is_none());
    assert!(fetch.with_ties);
}

#[test]
fn offset_rows_and_limit() {
    let select = select("SELECT * FROM t LIMIT 5 OFFSET 10 ROWS");
    assert!(select.limit.is_some());
    assert!(select.offset.is_some());
}

#[test]
fn for_update_and_share_locking() {
    let select = select("SELECT * FROM t FOR UPDATE OF t NOWAIT FOR SHARE SKIP LOCKED");
    assert_eq!(select.locking.len(), 2);
    assert_eq!(select.locking[0].strength, LockStrength::Update);
    assert_eq!(select.locking[0].of.len(), 1);
    assert_eq!(select.locking[0].wait, LockWait::NoWait);
    assert_eq!(select.locking[1].strength, LockStrength::Share);
    assert_eq!(select.locking[1].wait, LockWait::SkipLocked);
}

#[test]
fn order_by_using_operator() {
    let select = select("SELECT * FROM t ORDER BY a USING < NULLS FIRST");
    assert_eq!(select.order_by.len(), 1);
    assert_eq!(select.order_by[0].using.as_deref(), Some("<"));
    assert!(select.order_by[0].order.is_none());
    assert_eq!(select.order_by[0].nulls, Some(NullsOrder::First));
}

// ---------------------------------------------------------------------------
// CREATE TABLE options
// ---------------------------------------------------------------------------

#[test]
fn create_table_storage_options() {
    let statement = parse_one(
        "CREATE TABLE t (a int) USING heap WITH (fillfactor = 70, autovacuum_enabled = false) \
         TABLESPACE ts PARTITION BY RANGE (a)",
    );
    let create = match statement {
        Statement::CreateTable(create) => create,
        other => panic!("expected CREATE TABLE, got {other:?}"),
    };
    assert_eq!(create.using.as_ref().map(Ident::as_str), Some("heap"));
    assert_eq!(create.storage_parameters.len(), 2);
    assert!(matches!(
        create.storage_parameters[0].value.kind,
        ExprKind::Literal(Literal::Number(_))
    ));
    assert!(matches!(
        create.storage_parameters[1].value.kind,
        ExprKind::Literal(Literal::Boolean(false))
    ));
    assert!(create.tablespace.is_some());
    let partition = create.partition_by.expect("partition by");
    assert_eq!(partition.strategy, PartitionStrategy::Range);
    assert_eq!(partition.columns.len(), 1);
}

// ---------------------------------------------------------------------------
// Spans and errors
// ---------------------------------------------------------------------------

#[test]
fn spans_point_at_extended_constructs() {
    let sql = "WITH x AS (SELECT 1) SELECT sum(a) OVER \
               (ORDER BY b ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM x";
    let select = select(sql);
    let with = select.with.expect("with");
    assert_eq!(with.span.text(sql), "WITH x AS (SELECT 1)");
    let body = match select.body {
        SelectBody::Simple(body) => *body,
        other => panic!("expected simple select, got {other:?}"),
    };
    let call = function_call(&body.targets[0]);
    let WindowRef::Spec(spec) = call.over.as_deref().expect("over") else {
        panic!("expected spec");
    };
    let frame = spec.frame.as_ref().expect("frame");
    assert_eq!(
        frame.span.text(sql),
        "ROWS BETWEEN 1 PRECEDING AND CURRENT ROW"
    );
}

#[test]
fn error_for_with_without_parentheses() {
    let error = parse_sql("WITH x AS SELECT 1").expect_err("must fail");
    assert_eq!(error.position, 10);
    assert_eq!(error.near, "SELECT");
}

#[test]
fn error_for_malformed_window_frame() {
    let error =
        parse_sql("SELECT sum(a) OVER (ROWS BETWEEN 1 AND 2) FROM t").expect_err("must fail");
    assert_eq!(error.near, "AND");
}

#[test]
fn error_for_incomplete_fetch() {
    let error = parse_sql("SELECT * FROM t FETCH FIRST 5 ROWS").expect_err("must fail");
    assert_eq!(error.near, "");
}

#[test]
fn error_for_invalid_numeric_underscore() {
    let error = lex("1__0").expect_err("must fail");
    assert!(error.message.contains("trailing junk"));
}

#[test]
fn error_for_invalid_bit_string() {
    let error = lex("B'102'").expect_err("must fail");
    assert!(error.message.contains("bit-string"));
}

#[test]
fn error_for_invalid_unicode_escape() {
    let error = parse_sql(r"SELECT U&'\00zz'").expect_err("must fail");
    assert!(error.message.contains("Unicode escape"));
}

#[test]
fn empty_statement_spans() {
    let statements = parse_sql(";").expect("parse");
    assert_eq!(statements.len(), 1);
    assert_eq!(statements[0].span(), Span::new(0, 1));
}

#[test]
fn parenthesized_subquery_expression_is_not_a_select() {
    let statements = parse_sql("SELECT ((SELECT 1) + 1);").expect("parse");
    assert_eq!(statements.len(), 1);
    let statements = parse_sql("SELECT ((SELECT 1) + ((SELECT 2) IS NULL));").expect("parse");
    assert_eq!(statements.len(), 1);
}

fn trim_call(sql: &str) -> (String, Vec<String>) {
    let select = simple(sql);
    let call = function_call(&select.targets[0]);
    let name = call.name.parts[0].value.clone();
    let args = call
        .args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Expr(Expr {
                kind: ExprKind::Literal(Literal::String(value)),
                ..
            }) => value.clone(),
            other => panic!("expected string literal argument, got {other:?}"),
        })
        .collect();
    (name, args)
}

#[test]
fn trim_default_form_targets_btrim_with_string_only() {
    let (name, args) = trim_call("SELECT TRIM('  x  ')");
    assert_eq!(name, "btrim");
    assert_eq!(args, vec!["  x  ".to_owned()]);
}

#[test]
fn trim_from_form_reorders_string_before_characters() {
    // PostgreSQL's grammar appends the trim characters after the string:
    // TRIM('x' FROM 'xxaxx') is btrim('xxaxx', 'x').
    let (name, args) = trim_call("SELECT TRIM('x' FROM 'xxaxx')");
    assert_eq!(name, "btrim");
    assert_eq!(args, vec!["xxaxx".to_owned(), "x".to_owned()]);
}

#[test]
fn trim_direction_selects_ltrim_and_rtrim() {
    let (name, args) = trim_call("SELECT TRIM(LEADING 'x' FROM 'xxaxx')");
    assert_eq!(name, "ltrim");
    assert_eq!(args, vec!["xxaxx".to_owned(), "x".to_owned()]);

    let (name, args) = trim_call("SELECT TRIM(TRAILING 'x' FROM 'xxaxx')");
    assert_eq!(name, "rtrim");
    assert_eq!(args, vec!["xxaxx".to_owned(), "x".to_owned()]);

    let (name, args) = trim_call("SELECT TRIM(BOTH 'x' FROM 'xxaxx')");
    assert_eq!(name, "btrim");
    assert_eq!(args, vec!["xxaxx".to_owned(), "x".to_owned()]);
}

#[test]
fn trim_direction_without_characters_keeps_string_only() {
    let (name, args) = trim_call("SELECT TRIM(LEADING FROM '  x  ')");
    assert_eq!(name, "ltrim");
    assert_eq!(args, vec!["  x  ".to_owned()]);

    let (name, args) = trim_call("SELECT TRIM(TRAILING FROM '  x  ')");
    assert_eq!(name, "rtrim");
    assert_eq!(args, vec!["  x  ".to_owned()]);

    for sql in [
        "SELECT TRIM(FROM '  x  ')",
        "SELECT TRIM(BOTH FROM '  x  ')",
    ] {
        let (name, args) = trim_call(sql);
        assert_eq!(name, "btrim", "{sql}");
        assert_eq!(args, vec!["  x  ".to_owned()], "{sql}");
    }
}

#[test]
fn trim_comma_form_keeps_source_order() {
    let (name, args) = trim_call("SELECT TRIM('xxaxx', 'x')");
    assert_eq!(name, "btrim");
    assert_eq!(args, vec!["xxaxx".to_owned(), "x".to_owned()]);
}
