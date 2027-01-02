//! Tests for the extended DDL grammar and its deparsing.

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

#[test]
fn create_sequence_all_options() {
    let statement = parse_one(
        "CREATE SEQUENCE IF NOT EXISTS s AS bigint INCREMENT BY 2 MINVALUE 1 \
         MAXVALUE 100 START WITH 5 CACHE 10 CYCLE OWNED BY t.c",
    );
    let sequence = match statement {
        Statement::CreateSequence(sequence) => sequence,
        other => panic!("expected CREATE SEQUENCE, got {other:?}"),
    };
    assert!(sequence.if_not_exists);
    assert_eq!(sequence.options.len(), 8);
    assert!(matches!(
        sequence.options[0].kind,
        SequenceOptionKind::DataType(_)
    ));
    assert!(matches!(
        sequence.options[7].kind,
        SequenceOptionKind::OwnedBy(Some(_))
    ));
    roundtrip(
        "CREATE SEQUENCE IF NOT EXISTS s AS bigint INCREMENT BY 2 MINVALUE 1 \
         MAXVALUE 100 START WITH 5 CACHE 10 CYCLE OWNED BY t.c",
    );
}

#[test]
fn create_sequence_no_values() {
    let sequence = match parse_one("CREATE TEMP SEQUENCE s NO MINVALUE NO MAXVALUE NO CYCLE") {
        Statement::CreateSequence(sequence) => sequence,
        other => panic!("expected CREATE SEQUENCE, got {other:?}"),
    };
    assert!(sequence.temporary);
    assert_eq!(sequence.options.len(), 3);
    assert!(matches!(
        sequence.options[0].kind,
        SequenceOptionKind::MinValue(None)
    ));
    assert!(matches!(
        sequence.options[2].kind,
        SequenceOptionKind::Cycle(false)
    ));
    roundtrip("CREATE TEMP SEQUENCE s NO MINVALUE NO MAXVALUE NO CYCLE");
}

#[test]
fn alter_sequence_restart() {
    let alter = match parse_one("ALTER SEQUENCE IF EXISTS s RESTART WITH 5 INCREMENT BY 1") {
        Statement::AlterSequence(alter) => alter,
        other => panic!("expected ALTER SEQUENCE, got {other:?}"),
    };
    assert!(alter.if_exists);
    assert_eq!(alter.options.len(), 2);
    assert!(matches!(
        alter.options[0].kind,
        SequenceOptionKind::Restart(Some(_))
    ));
    roundtrip("ALTER SEQUENCE IF EXISTS s RESTART WITH 5 INCREMENT BY 1");
}

#[test]
fn create_view_or_replace_columns() {
    let view = match parse_one("CREATE OR REPLACE TEMP VIEW v (a, b) AS SELECT 1, 2") {
        Statement::CreateView(view) => view,
        other => panic!("expected CREATE VIEW, got {other:?}"),
    };
    assert!(view.or_replace);
    assert!(view.temporary);
    assert_eq!(view.columns.len(), 2);
    assert!(view.check_option.is_none());
    roundtrip("CREATE OR REPLACE TEMP VIEW v (a, b) AS SELECT 1, 2");
}

#[test]
fn create_view_check_option() {
    let view = match parse_one("CREATE VIEW v AS SELECT 1 WITH LOCAL CHECK OPTION") {
        Statement::CreateView(view) => view,
        other => panic!("expected CREATE VIEW, got {other:?}"),
    };
    assert_eq!(view.check_option, Some(CheckOption::Local));
    roundtrip("CREATE VIEW v AS SELECT 1 WITH LOCAL CHECK OPTION");
}

#[test]
fn create_schema_forms() {
    let schema = match parse_one("CREATE SCHEMA IF NOT EXISTS s AUTHORIZATION bob") {
        Statement::CreateSchema(schema) => schema,
        other => panic!("expected CREATE SCHEMA, got {other:?}"),
    };
    assert!(schema.if_not_exists);
    assert!(schema.name.is_some());
    assert!(schema.authorization.is_some());
    assert!(schema.elements.is_empty());
    let schema = match parse_one("CREATE SCHEMA AUTHORIZATION bob") {
        Statement::CreateSchema(schema) => schema,
        other => panic!("expected CREATE SCHEMA, got {other:?}"),
    };
    assert!(schema.name.is_none());
    assert!(schema.authorization.is_some());
    roundtrip("CREATE SCHEMA IF NOT EXISTS s AUTHORIZATION bob");
    roundtrip("CREATE SCHEMA AUTHORIZATION bob");
}

#[test]
fn create_role_options() {
    let role = match parse_one("CREATE ROLE app LOGIN PASSWORD 'secret' CONNECTION LIMIT 10") {
        Statement::CreateRole(role) => role,
        other => panic!("expected CREATE ROLE, got {other:?}"),
    };
    assert_eq!(role.options.len(), 3);
    assert_eq!(role.options[0].name, "LOGIN");
    assert_eq!(role.options[1].value.as_deref(), Some("secret"));
    assert_eq!(role.options[2].name, "CONNECTION LIMIT");
    roundtrip("CREATE ROLE app LOGIN PASSWORD 'secret' CONNECTION LIMIT 10");
}

#[test]
fn create_domain_constraints() {
    let domain = match parse_one(
        "CREATE DOMAIN positive AS int COLLATE \"C\" DEFAULT 1 CHECK (VALUE > 0) NOT NULL",
    ) {
        Statement::CreateDomain(domain) => domain,
        other => panic!("expected CREATE DOMAIN, got {other:?}"),
    };
    assert_eq!(domain.type_name.words, vec!["int"]);
    assert!(domain.collate.is_some());
    assert!(domain.default.is_some());
    assert_eq!(domain.constraints.len(), 2);
    roundtrip("CREATE DOMAIN positive AS int COLLATE \"C\" DEFAULT 1 CHECK (VALUE > 0) NOT NULL");
}

#[test]
fn create_type_as_enum() {
    let type_stmt = match parse_one("CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')") {
        Statement::CreateType(type_stmt) => type_stmt,
        other => panic!("expected CREATE TYPE, got {other:?}"),
    };
    assert_eq!(type_stmt.labels, vec!["sad", "ok", "happy"]);
    roundtrip("CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')");
}

#[test]
fn create_function_arguments_and_body() {
    let function = match parse_one(
        "CREATE OR REPLACE FUNCTION add(a int, b int DEFAULT 0, OUT total int) \
         RETURNS int LANGUAGE sql AS $$ SELECT a + b $$ IMMUTABLE STRICT",
    ) {
        Statement::CreateFunction(function) => function,
        other => panic!("expected CREATE FUNCTION, got {other:?}"),
    };
    assert!(function.or_replace);
    assert_eq!(function.args.len(), 3);
    assert_eq!(function.args[0].mode, FunctionParamMode::In);
    match function.args[1].default.as_ref() {
        Some(Expr {
            kind: ExprKind::Literal(Literal::Number(value)),
            ..
        }) => assert_eq!(value, "0"),
        other => panic!("expected DEFAULT 0, got {other:?}"),
    }
    assert_eq!(function.args[2].mode, FunctionParamMode::Out);
    assert_eq!(function.language.as_ref().map(Ident::as_str), Some("sql"));
    assert!(
        function
            .body
            .as_deref()
            .unwrap_or("")
            .contains("SELECT a + b")
    );
    assert_eq!(function.options.len(), 2);
    roundtrip(
        "CREATE OR REPLACE FUNCTION add(a int, b int DEFAULT 0, OUT total int) \
         RETURNS int LANGUAGE sql AS $$ SELECT a + b $$ IMMUTABLE STRICT",
    );
}

#[test]
fn create_function_plpgsql_body() {
    let sql = "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $body$ \
               BEGIN NEW.a := 1; RETURN NEW; END; $body$";
    let function = match parse_one(sql) {
        Statement::CreateFunction(function) => function,
        other => panic!("expected CREATE FUNCTION, got {other:?}"),
    };
    assert!(
        function
            .body
            .as_deref()
            .unwrap_or("")
            .contains("RETURN NEW")
    );
    roundtrip(sql);
}

#[test]
fn create_function_variadic_and_inout() {
    roundtrip(
        "CREATE FUNCTION f(VARIADIC xs int[], INOUT result text) RETURNS text \
         LANGUAGE sql AS 'x'",
    );
}

#[test]
fn create_trigger_basic() {
    let trigger = match parse_one(
        "CREATE TRIGGER audit AFTER INSERT OR UPDATE OF a, b ON t FOR EACH ROW \
         WHEN (NEW.a > 0) EXECUTE FUNCTION audit_fn('x', 'y')",
    ) {
        Statement::CreateTrigger(trigger) => trigger,
        other => panic!("expected CREATE TRIGGER, got {other:?}"),
    };
    assert_eq!(trigger.timing, TriggerTiming::After);
    assert_eq!(trigger.events.len(), 2);
    assert!(trigger.for_each_row);
    assert!(trigger.when.is_some());
    assert_eq!(trigger.args.len(), 2);
    roundtrip(
        "CREATE TRIGGER audit AFTER INSERT OR UPDATE OF a, b ON t FOR EACH ROW \
         WHEN (NEW.a > 0) EXECUTE FUNCTION audit_fn('x', 'y')",
    );
}

#[test]
fn comment_on_function_constraint_and_column() {
    let statements = parse_sql(
        "COMMENT ON FUNCTION f(int, text) IS 'fn'; \
         COMMENT ON CONSTRAINT c ON t IS 'ck'; \
         COMMENT ON COLUMN t.a IS NULL",
    )
    .expect("parse");
    assert_eq!(statements.len(), 3);
    match &statements[0] {
        Statement::Comment(comment) => {
            assert_eq!(comment.object_type, "FUNCTION");
            assert_eq!(comment.arguments.as_ref().map(Vec::len), Some(2));
        }
        other => panic!("expected COMMENT, got {other:?}"),
    }
    match &statements[1] {
        Statement::Comment(comment) => {
            assert_eq!(comment.object_type, "CONSTRAINT");
            assert!(comment.on_object.is_some());
        }
        other => panic!("expected COMMENT, got {other:?}"),
    }
    match &statements[2] {
        Statement::Comment(comment) => {
            assert_eq!(comment.object_type, "COLUMN");
            assert!(comment.comment.is_none());
        }
        other => panic!("expected COMMENT, got {other:?}"),
    }
    for statement in &statements {
        assert!(roundtrip_ok(statement), "{statement:?}");
    }
}

#[test]
fn unicode_strings_in_non_expression_contexts() {
    let sql = r"COMMENT ON TABLE t IS U&'caf#00E9 #D83D#DE00' UESCAPE '#'";
    let Statement::Comment(comment) = parse_one(sql) else {
        panic!("expected COMMENT");
    };
    assert_eq!(comment.comment.as_deref(), Some("café 😀"));
    roundtrip(sql);

    let sql = r"CREATE TYPE u_mood AS ENUM (U&'\006F\006B', U&'#D83D#DE00' UESCAPE '#')";
    let Statement::CreateType(typ) = parse_one(sql) else {
        panic!("expected CREATE TYPE");
    };
    assert_eq!(typ.labels, ["ok", "😀"]);
    roundtrip(sql);

    let sql = r"CREATE FUNCTION u_literal_func() RETURNS text LANGUAGE SQL AS U&'SELECT ''caf\00E9'''";
    let Statement::CreateFunction(function) = parse_one(sql) else {
        panic!("expected CREATE FUNCTION");
    };
    assert_eq!(function.body.as_deref(), Some("SELECT 'café'"));
    roundtrip(sql);

    let sql = r"COPY (SELECT 'x') TO STDOUT WITH (FORMAT csv, DELIMITER U&'\002c')";
    let Statement::Copy(copy) = parse_one(sql) else {
        panic!("expected COPY");
    };
    assert_eq!(
        copy.options[1].value,
        Some(CopyOptionValue::String(",".to_owned()))
    );
    roundtrip(sql);

    for sql in [
        r"SELECT DATE U&'2024-01-01'",
        r"SELECT INTERVAL U&'\0031 day'",
        r"SELECT U&'caf#00E9' UESCAPE E'#'",
        r"SELECT U&'caf#00E9' UESCAPE $$#$$",
        r"SELECT U&'#0041' /* comment */ UESCAPE '#'",
        r"SELECT U&'test' AS uescape",
    ] {
        roundtrip(sql);
        assert!(
            rusty_sql::parse_sql_recover(sql).diagnostics.is_empty(),
            "{sql}"
        );
    }

    let Statement::Select(select) =
        parse_one(r"SELECT DATE U&'2024-01-01', INTERVAL U&'\0031 day'")
    else {
        panic!("expected SELECT");
    };
    let SelectBody::Simple(body) = &select.body else {
        panic!("expected simple SELECT");
    };
    assert!(matches!(
        &body.targets[0].kind,
        SelectItemKind::Expr(Expr { kind: ExprKind::TypedLiteral(literal), .. })
            if literal.value == "2024-01-01"
    ));
    assert!(matches!(
        &body.targets[1].kind,
        SelectItemKind::Expr(Expr { kind: ExprKind::Interval(literal), .. })
            if literal.value == "1 day"
    ));

    for sql in [
        r"COMMENT ON TABLE t IS U&'\0000'",
        r"COMMENT ON TABLE t IS U&'\D83D'",
        r"COMMENT ON TABLE t IS U&'text' UESCAPE",
        r"SELECT U&'text' UESCAPE",
        r"SELECT U&'text' UESCAPE U&'#'",
        r"SELECT U&'text' UESCAPE '##'",
        r"SELECT U&'text' UESCAPE 5",
        r#"SELECT U&'text' UESCAPE '"'"#,
    ] {
        assert!(parse_sql(sql).is_err(), "{sql}");
        assert!(
            !rusty_sql::parse_sql_recover(sql).diagnostics.is_empty(),
            "{sql}"
        );
    }
}

#[test]
fn unicode_string_spans_after_inline_copy_data() {
    let sql = "COPY t FROM STDIN;\nhello\n\\.\nSELECT U&'#0041' UESCAPE '#'";
    let statements = parse_sql(sql).expect("parse");
    let Statement::Select(select) = &statements[1] else {
        panic!("expected SELECT");
    };
    let SelectBody::Simple(body) = &select.body else {
        panic!("expected simple SELECT");
    };
    let SelectItemKind::Expr(expr) = &body.targets[0].kind else {
        panic!("expected expression");
    };
    assert!(matches!(&expr.kind, ExprKind::Literal(Literal::String(value)) if value == "A"));
    assert_eq!(expr.span.text(sql), "U&'#0041' UESCAPE '#'");

    let invalid = "COPY t FROM STDIN;\nhello\n\\.\nSELECT U&'\\0000'";
    let error = parse_sql(invalid).expect_err("invalid Unicode escape");
    assert_eq!(error.position, invalid.find("U&").unwrap());
}

#[test]
fn comment_on_materialized_view() {
    let comment = match parse_one("COMMENT ON MATERIALIZED VIEW mv IS 'x'") {
        Statement::Comment(comment) => comment,
        other => panic!("expected COMMENT, got {other:?}"),
    };
    assert_eq!(comment.object_type, "MATERIALIZED VIEW");
    roundtrip("COMMENT ON MATERIALIZED VIEW mv IS 'x'");
}

#[test]
fn new_statements_deparse_roundtrip() {
    for sql in [
        "CREATE SEQUENCE IF NOT EXISTS s AS bigint INCREMENT BY 2 MINVALUE 1 \
         MAXVALUE 100 START WITH 5 CACHE 10 CYCLE OWNED BY t.c",
        "ALTER SEQUENCE IF EXISTS s RESTART WITH 5 INCREMENT BY 1",
        "CREATE OR REPLACE TEMP VIEW v (a, b) AS SELECT 1, 2",
        "CREATE VIEW v AS SELECT 1 WITH LOCAL CHECK OPTION",
        "CREATE SCHEMA IF NOT EXISTS s AUTHORIZATION bob",
        "CREATE ROLE app LOGIN PASSWORD 'secret' CONNECTION LIMIT 10",
        "CREATE DOMAIN positive AS int COLLATE \"C\" DEFAULT 1 CHECK (VALUE > 0) NOT NULL",
        "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')",
        "CREATE FUNCTION add(a int, b int DEFAULT 0) RETURNS int LANGUAGE sql AS $$ SELECT a + b $$",
        "CREATE TRIGGER audit AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION audit_fn()",
        "COMMENT ON FUNCTION f(int, text) IS 'fn'",
        "COMMENT ON CONSTRAINT c ON t IS 'ck'",
    ] {
        roundtrip(sql);
    }
}

#[test]
fn create_sequence_deparse_golden() {
    let statement = parse_one("CREATE SEQUENCE s START 1");
    assert_eq!(
        deparse_statement(&statement),
        "CREATE SEQUENCE s START WITH 1"
    );
}

#[test]
fn create_view_deparse_golden() {
    let statement = parse_one("CREATE VIEW v AS SELECT 1");
    assert_eq!(deparse_statement(&statement), "CREATE VIEW v AS SELECT 1");
}

#[test]
fn create_type_deparse_golden() {
    let statement = parse_one("CREATE TYPE mood AS ENUM ('a', 'b')");
    assert_eq!(
        deparse_statement(&statement),
        "CREATE TYPE mood AS ENUM ('a', 'b')"
    );
}

#[test]
fn create_trigger_deparse_golden() {
    let statement = parse_one("CREATE TRIGGER t BEFORE DELETE ON x EXECUTE FUNCTION f()");
    assert_eq!(
        deparse_statement(&statement),
        "CREATE TRIGGER t BEFORE DELETE ON x EXECUTE FUNCTION f"
    );
}

#[test]
fn malformed_create_sequence_reports_end_position() {
    let sql = "CREATE SEQUENCE s INCREMENT";
    let error = parse_sql(sql).expect_err("must fail");
    assert_eq!(error.position, sql.len());
    assert_eq!(error.near, "");
}

#[test]
fn malformed_create_function_reports_keyword() {
    let error =
        parse_sql("CREATE FUNCTION f(a int) RETURNS LANGUAGE sql AS 'x'").expect_err("must fail");
    assert_eq!(error.near, "language");
}

#[test]
fn malformed_create_trigger_reports_missing_event() {
    let error =
        parse_sql("CREATE TRIGGER t AFTER ON x EXECUTE FUNCTION f()").expect_err("must fail");
    assert_eq!(error.near, "ON");
}

#[test]
fn malformed_create_view_missing_query() {
    let error = parse_sql("CREATE VIEW v AS").expect_err("must fail");
    assert_eq!(error.near, "");
}
