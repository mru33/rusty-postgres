//! Tests for MERGE, JSON path, SQL/JSON functions and the extended COPY grammar.

use rusty_sql::ast::*;
use rusty_sql::jsonpath::{
    ArraySelector, JsonPathBinaryOp, JsonPathExpr, JsonPathLiteral, JsonPathMode, JsonPathUnaryOp,
    parse_jsonpath,
};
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

fn select_targets(sql: &str) -> Vec<SelectItem> {
    match parse_one(sql) {
        Statement::Select(select) => match select.body {
            SelectBody::Simple(body) => body.targets,
            other => panic!("expected simple select, got {other:?}"),
        },
        other => panic!("expected SELECT, got {other:?}"),
    }
}

fn target_expr(item: &SelectItem) -> &Expr {
    match &item.kind {
        SelectItemKind::Expr(expr) => expr,
        other => panic!("expected expression, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// MERGE
// ---------------------------------------------------------------------------

#[test]
fn merge_update_insert_delete_returning() {
    let statement = parse_one(
        "MERGE INTO t AS target USING u AS source ON target.id = source.id \
         WHEN MATCHED AND source.deleted THEN DELETE \
         WHEN MATCHED THEN UPDATE SET a = source.a \
         WHEN NOT MATCHED THEN INSERT (id, a) VALUES (source.id, source.a) \
         RETURNING target.id",
    );
    let merge = match statement {
        Statement::Merge(merge) => merge,
        other => panic!("expected MERGE, got {other:?}"),
    };
    assert_eq!(
        merge.target_alias.as_ref().map(Ident::as_str),
        Some("target")
    );
    assert!(matches!(merge.source, FromRelation::Table { .. }));
    assert_eq!(merge.whens.len(), 3);
    assert!(merge.whens[0].matched);
    assert!(merge.whens[0].condition.is_some());
    assert!(matches!(merge.whens[0].action, MergeAction::Delete));
    assert!(matches!(merge.whens[1].action, MergeAction::Update { .. }));
    match &merge.whens[2].action {
        MergeAction::Insert {
            columns, values, ..
        } => {
            assert_eq!(columns.len(), 2);
            assert_eq!(values.len(), 2);
        }
        other => panic!("expected MERGE INSERT, got {other:?}"),
    }
    assert_eq!(merge.returning.len(), 1);
}

#[test]
fn merge_do_nothing_actions() {
    let merge = match parse_one(
        "MERGE INTO t USING u ON t.id = u.id \
         WHEN MATCHED THEN DO NOTHING \
         WHEN NOT MATCHED THEN DO NOTHING",
    ) {
        Statement::Merge(merge) => merge,
        other => panic!("expected MERGE, got {other:?}"),
    };
    assert!(!merge.whens[1].matched);
    assert!(matches!(merge.whens[0].action, MergeAction::DoNothing));
    assert!(matches!(merge.whens[1].action, MergeAction::DoNothing));
}

#[test]
fn merge_source_subquery() {
    let merge = match parse_one(
        "MERGE INTO t USING (SELECT 1 AS id) AS s ON t.id = s.id \
         WHEN MATCHED THEN DELETE",
    ) {
        Statement::Merge(merge) => merge,
        other => panic!("expected MERGE, got {other:?}"),
    };
    assert!(matches!(
        merge.source,
        FromRelation::Subquery { alias: Some(_), .. }
    ));
}

#[test]
fn merge_roundtrips() {
    for sql in [
        "MERGE INTO t AS target USING u AS source ON target.id = source.id \
         WHEN MATCHED AND source.deleted THEN DELETE \
         WHEN MATCHED THEN UPDATE SET a = source.a \
         WHEN NOT MATCHED THEN INSERT (id, a) VALUES (source.id, source.a) \
         RETURNING target.id",
        "MERGE INTO t USING (SELECT 1 AS id) AS s ON t.id = s.id \
         WHEN NOT MATCHED THEN INSERT VALUES (s.id) \
         WHEN MATCHED THEN DO NOTHING",
        "WITH x AS (SELECT 1) MERGE INTO t USING x ON t.id = x.id \
         WHEN MATCHED THEN DELETE",
    ] {
        roundtrip(sql);
    }
}

// ---------------------------------------------------------------------------
// jsonpath
// ---------------------------------------------------------------------------

#[test]
fn jsonpath_member_and_wildcard() {
    let path = parse_jsonpath("$.a[*]").expect("path");
    assert_eq!(path.mode, JsonPathMode::Lax);
    match path.expr {
        JsonPathExpr::ArrayIndex { base, selector } => {
            assert_eq!(selector, ArraySelector::Wildcard);
            assert!(matches!(
                *base,
                JsonPathExpr::Member {
                    key,
                    recursive: false,
                    ..
                } if key == "a"
            ));
        }
        other => panic!("expected array index, got {other:?}"),
    }
}

#[test]
fn jsonpath_filter_comparison() {
    let path = parse_jsonpath("$.a[*] ? (@ > 2)").expect("path");
    match path.expr {
        JsonPathExpr::Filter { predicate, .. } => match *predicate {
            JsonPathExpr::Binary { op, left, right } => {
                assert_eq!(op, JsonPathBinaryOp::Gt);
                assert!(matches!(*left, JsonPathExpr::Current));
                assert!(matches!(
                    *right,
                    JsonPathExpr::Literal(JsonPathLiteral::Number(2))
                ));
            }
            other => panic!("expected comparison, got {other:?}"),
        },
        other => panic!("expected filter, got {other:?}"),
    }
}

#[test]
fn jsonpath_boolean_precedence() {
    let path =
        parse_jsonpath("$.items[*] ? (@.price > 2 && @.price < 10 || @.sale)").expect("path");
    match path.expr {
        JsonPathExpr::Filter { predicate, .. } => match *predicate {
            JsonPathExpr::Binary { op, left, .. } => {
                assert_eq!(op, JsonPathBinaryOp::Or);
                assert!(matches!(
                    *left,
                    JsonPathExpr::Binary {
                        op: JsonPathBinaryOp::And,
                        ..
                    }
                ));
            }
            other => panic!("expected OR, got {other:?}"),
        },
        other => panic!("expected filter, got {other:?}"),
    }
}

#[test]
fn jsonpath_strict_and_lax_modes() {
    assert_eq!(
        parse_jsonpath("strict $.a").expect("path").mode,
        JsonPathMode::Strict
    );
    assert_eq!(
        parse_jsonpath("lax $.a").expect("path").mode,
        JsonPathMode::Lax
    );
    assert_eq!(parse_jsonpath("$.a").expect("path").mode, JsonPathMode::Lax);
}

#[test]
fn jsonpath_range_last_and_recursive() {
    match parse_jsonpath("$[1 to 3]").expect("path").expr {
        JsonPathExpr::ArrayIndex { selector, .. } => assert_eq!(
            selector,
            ArraySelector::Range {
                start: Some(1),
                end: Some(3)
            }
        ),
        other => panic!("expected range, got {other:?}"),
    }
    match parse_jsonpath("$[last]").expect("path").expr {
        JsonPathExpr::ArrayIndex { selector, .. } => {
            assert_eq!(selector, ArraySelector::Last);
        }
        other => panic!("expected last, got {other:?}"),
    }
    match parse_jsonpath("$.**.a").expect("path").expr {
        JsonPathExpr::Member { recursive, .. } => assert!(recursive),
        other => panic!("expected recursive member, got {other:?}"),
    }
}

#[test]
fn jsonpath_unary_and_function() {
    let path = parse_jsonpath("$.a ? (!exists(@.b) && -@.c < 0)").expect("path");
    match path.expr {
        JsonPathExpr::Filter { predicate, .. } => match *predicate {
            JsonPathExpr::Binary { left, .. } => match *left {
                JsonPathExpr::Unary { op, expr } => {
                    assert_eq!(op, JsonPathUnaryOp::Not);
                    assert!(matches!(
                        *expr,
                        JsonPathExpr::Function {
                            name,
                            args,
                        } if name == "exists" && args.len() == 1
                    ));
                }
                other => panic!("expected NOT, got {other:?}"),
            },
            other => panic!("expected binary, got {other:?}"),
        },
        other => panic!("expected filter, got {other:?}"),
    }
}

#[test]
fn jsonpath_error_positions() {
    let error = parse_jsonpath("$.a[").expect_err("must fail");
    assert_eq!(error.position, 4);
    let error = parse_jsonpath("$.a[*] ? (@ > )").expect_err("must fail");
    assert_eq!(error.position, 14);
    let error = parse_jsonpath("$.a ? (@ # 1)").expect_err("must fail");
    assert_eq!(error.position, 9);
}

#[test]
fn jsonpath_typed_literal_in_sql() {
    let targets = select_targets(r"SELECT jsonpath '$.a[*] ? (@ > 2)'");
    match &targets[0].kind {
        SelectItemKind::Expr(Expr {
            kind: ExprKind::TypedLiteral(literal),
            ..
        }) => {
            assert_eq!(literal.type_name.words, vec!["jsonpath"]);
            let path = parse_jsonpath(&literal.value).expect("path");
            assert!(matches!(path.expr, JsonPathExpr::Filter { .. }));
        }
        other => panic!("expected typed literal, got {other:?}"),
    }
}

#[test]
fn jsonpath_operators_in_sql() {
    let targets = select_targets("SELECT doc @? '$.a', doc @@ '$.b'");
    for (index, expected) in ["@?", "@@"].iter().enumerate() {
        match &targets[index].kind {
            SelectItemKind::Expr(Expr {
                kind: ExprKind::Binary { op, .. },
                ..
            }) => assert_eq!(op, &BinaryOp::Other((*expected).to_string())),
            other => panic!("expected binary operator, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// SQL/JSON functions
// ---------------------------------------------------------------------------

#[test]
fn json_exists_with_on_error() {
    let targets = select_targets("SELECT JSON_EXISTS(doc, '$.a' TRUE ON ERROR)");
    match &target_expr(&targets[0]).kind {
        ExprKind::JsonFunction(function) => {
            assert_eq!(function.kind, JsonFunctionKind::Exists);
            let error = function.on_error.as_ref().expect("on error");
            assert_eq!(error.kind, JsonBehaviorKind::True);
        }
        other => panic!("expected JSON function, got {other:?}"),
    }
}

#[test]
fn json_value_returning_and_behaviors() {
    let targets = select_targets(
        "SELECT JSON_VALUE(doc, '$.a' RETURNING int DEFAULT 0 ON EMPTY ERROR ON ERROR)",
    );
    match &target_expr(&targets[0]).kind {
        ExprKind::JsonFunction(function) => {
            assert_eq!(function.kind, JsonFunctionKind::Value);
            assert_eq!(
                function.returning.as_ref().map(|t| t.words.clone()),
                Some(vec!["int".to_string()])
            );
            assert!(matches!(
                function.on_empty,
                Some(JsonBehavior {
                    kind: JsonBehaviorKind::Default,
                    expr: Some(_),
                    ..
                })
            ));
            assert_eq!(
                function.on_error.as_ref().map(|b| b.kind),
                Some(JsonBehaviorKind::Error)
            );
        }
        other => panic!("expected JSON function, got {other:?}"),
    }
}

#[test]
fn json_query_format_and_empty_array() {
    let targets = select_targets(
        "SELECT JSON_QUERY(doc, '$.a' RETURNING json FORMAT JSON EMPTY ARRAY ON EMPTY)",
    );
    match &target_expr(&targets[0]).kind {
        ExprKind::JsonFunction(function) => {
            assert_eq!(function.kind, JsonFunctionKind::Query);
            assert!(function.format_json);
            assert_eq!(
                function.on_empty.as_ref().map(|b| b.kind),
                Some(JsonBehaviorKind::EmptyArray)
            );
        }
        other => panic!("expected JSON function, got {other:?}"),
    }
}

#[test]
fn json_table_basic() {
    let targets = select_targets(
        "SELECT JSON_TABLE(doc, '$.a' COLUMNS (id int PATH '$.id', ord FOR ORDINALITY))",
    );
    match &target_expr(&targets[0]).kind {
        ExprKind::JsonTable(table) => {
            assert_eq!(table.columns.len(), 2);
            assert!(table.columns[0].path.is_some());
            assert!(table.columns[1].ordinality);
        }
        other => panic!("expected JSON_TABLE, got {other:?}"),
    }
}

#[test]
fn json_functions_roundtrip() {
    for sql in [
        "SELECT JSON_EXISTS(doc, '$.a' TRUE ON ERROR)",
        "SELECT JSON_VALUE(doc, '$.a' RETURNING int DEFAULT 0 ON EMPTY ERROR ON ERROR)",
        "SELECT JSON_QUERY(doc, '$.a' RETURNING json FORMAT JSON EMPTY ARRAY ON EMPTY)",
        "SELECT JSON_TABLE(doc, '$.a' COLUMNS (id int PATH '$.id', ord FOR ORDINALITY))",
    ] {
        roundtrip(sql);
    }
}

// ---------------------------------------------------------------------------
// COPY
// ---------------------------------------------------------------------------

#[test]
fn copy_from_file_all_option_forms() {
    let statement = parse_one(
        r#"COPY t (a, b) FROM '/tmp/x.csv' WITH (FORMAT csv, FREEZE, DELIMITER ',',
           NULL '', HEADER, QUOTE '"', ESCAPE '\', ENCODING 'UTF8',
           ON_ERROR ignore, LOG_VERBOSITY verbose)"#,
    );
    let copy = match statement {
        Statement::Copy(copy) => copy,
        other => panic!("expected COPY, got {other:?}"),
    };
    assert!(copy.table.is_some());
    assert!(copy.query.is_none());
    assert_eq!(copy.options.len(), 10);
    let names: Vec<_> = copy.options.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "FORMAT",
            "FREEZE",
            "DELIMITER",
            "NULL",
            "HEADER",
            "QUOTE",
            "ESCAPE",
            "ENCODING",
            "ON_ERROR",
            "LOG_VERBOSITY"
        ]
    );
    assert_eq!(
        copy.options[0].value,
        Some(CopyOptionValue::Word("csv".to_string()))
    );
    assert_eq!(copy.options[1].value, None);
    assert_eq!(
        copy.options[2].value,
        Some(CopyOptionValue::String(",".to_string()))
    );
    assert_eq!(
        copy.options[5].value,
        Some(CopyOptionValue::String("\"".to_string()))
    );
    assert_eq!(
        copy.options[6].value,
        Some(CopyOptionValue::String("\\".to_string()))
    );
}

#[test]
fn copy_force_quote_and_column_lists() {
    let copy = match parse_one(
        "COPY t FROM STDIN WITH (FORCE_QUOTE *, FORCE_NOT_NULL (a, b), FORCE_NULL (c))",
    ) {
        Statement::Copy(copy) => copy,
        other => panic!("expected COPY, got {other:?}"),
    };
    assert_eq!(copy.options[0].value, Some(CopyOptionValue::Star));
    assert!(matches!(
        copy.options[1].value,
        Some(CopyOptionValue::Columns(_))
    ));
    assert!(matches!(
        copy.options[2].value,
        Some(CopyOptionValue::Columns(_))
    ));
}

#[test]
fn copy_query_to_stdout() {
    let copy = match parse_one("COPY (SELECT a FROM t) TO STDOUT WITH (FORMAT csv)") {
        Statement::Copy(copy) => copy,
        other => panic!("expected COPY, got {other:?}"),
    };
    assert!(copy.table.is_none());
    assert!(copy.query.is_some());
    assert_eq!(copy.direction, CopyDirection::To);
    assert_eq!(copy.target, CopyTarget::Stdout);
}

#[test]
fn copy_to_program() {
    let copy = match parse_one("COPY t TO PROGRAM 'gzip' WITH (FORMAT binary)") {
        Statement::Copy(copy) => copy,
        other => panic!("expected COPY, got {other:?}"),
    };
    assert_eq!(copy.target, CopyTarget::Program("gzip".to_string()));
    assert_eq!(
        copy.options[0].value,
        Some(CopyOptionValue::Word("binary".to_string()))
    );
}

#[test]
fn copy_forms_roundtrip() {
    for sql in [
        r#"COPY t (a, b) FROM '/tmp/x.csv' WITH (FORMAT csv, FREEZE, DELIMITER ',',
           NULL '', HEADER, QUOTE '"', ESCAPE '\', ENCODING 'UTF8',
           ON_ERROR ignore, LOG_VERBOSITY verbose)"#,
        "COPY t FROM STDIN WITH (FORCE_QUOTE *, FORCE_NOT_NULL (a, b), FORCE_NULL (c))",
        "COPY (SELECT a FROM t) TO STDOUT WITH (FORMAT csv)",
        "COPY t TO PROGRAM 'gzip' WITH (FORMAT binary)",
        "COPY t TO STDOUT WITH CSV HEADER",
    ] {
        roundtrip(sql);
    }
}

// ---------------------------------------------------------------------------
// INSERT edges
// ---------------------------------------------------------------------------

#[test]
fn insert_overriding_system_value() {
    let insert = match parse_one("INSERT INTO t OVERRIDING SYSTEM VALUE VALUES (1)") {
        Statement::Insert(insert) => insert,
        other => panic!("expected INSERT, got {other:?}"),
    };
    assert_eq!(insert.overriding, Some(Overriding::System));
}

#[test]
fn insert_overriding_user_value_with_columns() {
    let insert = match parse_one("INSERT INTO t (a) OVERRIDING USER VALUE VALUES (1)") {
        Statement::Insert(insert) => insert,
        other => panic!("expected INSERT, got {other:?}"),
    };
    assert_eq!(insert.overriding, Some(Overriding::User));
    assert_eq!(insert.columns.len(), 1);
}

#[test]
fn insert_on_conflict_constraint_do_update_where() {
    let insert = match parse_one(
        "INSERT INTO t VALUES (1) ON CONFLICT ON CONSTRAINT uq \
         DO UPDATE SET a = excluded.a WHERE t.a > 0",
    ) {
        Statement::Insert(insert) => insert,
        other => panic!("expected INSERT, got {other:?}"),
    };
    let conflict = insert.on_conflict.expect("on conflict");
    assert!(matches!(
        conflict.target,
        Some(ConflictTarget::Constraint(_))
    ));
    match conflict.action {
        ConflictAction::DoUpdate { where_clause, .. } => assert!(where_clause.is_some()),
        other => panic!("expected DO UPDATE, got {other:?}"),
    }
}

#[test]
fn insert_overriding_roundtrips() {
    for sql in [
        "INSERT INTO t OVERRIDING SYSTEM VALUE VALUES (1)",
        "INSERT INTO t (a) OVERRIDING USER VALUE VALUES (1)",
        "INSERT INTO t VALUES (1) ON CONFLICT ON CONSTRAINT uq \
         DO UPDATE SET a = excluded.a WHERE t.a > 0",
    ] {
        roundtrip(sql);
    }
}
