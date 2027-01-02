//! Integration tests for the lexer and parser.

use rusty_sql::ast::*;
use rusty_sql::lexer::*;
use rusty_sql::{Span, parse_sql};

fn parse_one(sql: &str) -> Statement {
    let mut statements = parse_sql(sql).expect("statement should parse");
    assert_eq!(statements.len(), 1, "expected exactly one statement");
    statements.remove(0)
}

fn select_stmt(sql: &str) -> SelectStmt {
    match parse_one(sql) {
        Statement::Select(select) => select,
        other => panic!("expected SELECT, got {other:?}"),
    }
}

fn simple_select(sql: &str) -> SimpleSelect {
    match select_stmt(sql).body {
        SelectBody::Simple(select) => *select,
        other => panic!("expected simple SELECT, got {other:?}"),
    }
}

fn first_expr(sql: &str) -> Expr {
    let select = simple_select(sql);
    let item = select.targets.first().expect("one target");
    match item.kind.clone() {
        SelectItemKind::Expr(expr) => expr,
        other => panic!("expected expression target, got {other:?}"),
    }
}

fn binary(expr: &Expr) -> (BinaryOp, &Expr, &Expr) {
    match &expr.kind {
        ExprKind::Binary { op, left, right } => (op.clone(), left.as_ref(), right.as_ref()),
        other => panic!("expected binary expression, got {other:?}"),
    }
}

fn kinds(sql: &str) -> Vec<TokenKind> {
    lex(sql)
        .expect("input should lex")
        .into_iter()
        .map(|token| token.kind)
        .collect()
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[test]
fn lexer_skips_line_and_nested_block_comments() {
    let tokens = kinds("SELECT 1 -- trailing\n/* outer /* inner */ done */ + 2");
    assert_eq!(
        tokens,
        vec![
            TokenKind::Keyword(Keyword::Select),
            TokenKind::Number("1".into()),
            TokenKind::Operator("+".into()),
            TokenKind::Number("2".into()),
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lexer_folds_unquoted_identifiers() {
    assert_eq!(
        kinds("SeLeCt Foo"),
        vec![
            TokenKind::Keyword(Keyword::Select),
            TokenKind::Ident("foo".into()),
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lexer_quoted_identifier_preserves_case_and_doubled_quotes() {
    assert_eq!(
        kinds(r#""Weird""Name""#),
        vec![
            TokenKind::QuotedIdent(r#"Weird"Name"#.into()),
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lexer_string_doubles_quotes() {
    assert_eq!(
        kinds("'it''s'"),
        vec![TokenKind::String("it's".into()), TokenKind::Eof]
    );
}

#[test]
fn lexer_standard_strings_keep_backslashes() {
    assert_eq!(
        kinds(r"'a\nb'"),
        vec![TokenKind::String(r"a\nb".into()), TokenKind::Eof]
    );
}

#[test]
fn lexer_escape_strings_decode_escapes() {
    assert_eq!(
        kinds(r"E'a\nb\t\\\'c'"),
        vec![TokenKind::String("a\nb\t\\'c".into()), TokenKind::Eof]
    );
}

#[test]
fn lexer_escape_string_bytes_and_unicode() {
    for (sql, expected) in [
        (r"E'\xC3\xA9'", "é"),
        (r"E'\303\251'", "é"),
        (r"E'\xF0\x9F\x98\x80'", "😀"),
        (r"E'\x41\7'", "A\u{7}"),
        (r"E'pré\xC3\xA9'", "préé"),
        ("E'\\xC3'\n'\\xA9'", "é"),
        (r"E'\501\xg'", "Axg"),
        (r"E'\u00e9\U0001F600'", "é😀"),
        (r"E'\uD83D\uDE00'", "😀"),
        (r"E'\uD83D\U0000DE00'", "😀"),
    ] {
        assert_eq!(
            kinds(sql),
            vec![TokenKind::String(expected.into()), TokenKind::Eof],
            "{sql}"
        );
        let query = format!("SELECT {sql}");
        assert!(
            matches!(first_expr(&query).kind, ExprKind::Literal(Literal::String(value)) if value == expected),
            "{sql}"
        );
        assert!(rusty_sql::roundtrip_ok(&parse_one(&query)), "{sql}");
    }

    for sql in [
        r"E'\xFF'",
        r"E'\xC3é'",
        r"E'\000'",
        r"E'\u0000'",
        r"E'\u123'",
        r"E'\U1'",
        r"E'\U00110000'",
        r"E'\uD83D'",
        r"E'\uDE00'",
        r"E'\uD83Dx\uDE00'",
        r"E'\uD83D\u0041'",
        "E'\\uD83D'\n'\\uDE00'",
    ] {
        assert!(lex(sql).is_err(), "{sql}");
    }
}

#[test]
fn lexer_concatenates_newline_separated_string_literals() {
    let sql = "'foo' -- first comment\r\n -- second comment\n'bar'";
    let tokens = lex(sql).expect("continued string");
    assert_eq!(tokens[0].kind, TokenKind::String("foobar".to_owned()));
    assert_eq!(tokens[0].span.text(sql), sql);
    assert_eq!(tokens[1].kind, TokenKind::Eof);

    let sql = "SELECT 'a' -- comment\r'b'";
    assert!(matches!(
        first_expr(sql).kind,
        ExprKind::Literal(Literal::String(value)) if value == "ab"
    ));
    assert!(rusty_sql::roundtrip_ok(&parse_one(sql)));

    let tokens = lex("'a' -- comment\r + 1").expect("line comment");
    assert_eq!(tokens[0].kind, TokenKind::String("a".to_owned()));
    assert_eq!(tokens[1].kind, TokenKind::Operator("+".to_owned()));

    let error = lex("SELECT 'a'\n'b").expect_err("unterminated continued string");
    assert_eq!(error.position, 7);
}

#[test]
fn lexer_continues_prefixed_literals_without_repeating_prefix() {
    let cases = [
        ("SELECT E'one\\n'\n 'two\\t'", "one\ntwo\t"),
        (r"SELECT U&'\00'
'61'", "a"),
        ("SELECT U&'!0'\n'061' UESCAPE '!'", "a"),
    ];
    for (sql, expected) in cases {
        assert!(matches!(
            first_expr(sql).kind,
            ExprKind::Literal(Literal::String(value)) if value == expected
        ));
        assert!(rusty_sql::roundtrip_ok(&parse_one(sql)), "{sql}");
    }

    let bit_sql = "SELECT B'10'\n'11'";
    assert!(matches!(
        first_expr(bit_sql).kind,
        ExprKind::Literal(Literal::BitString(value)) if value == "1011"
    ));
    assert!(rusty_sql::roundtrip_ok(&parse_one(bit_sql)));
    let hex_sql = "SELECT X'A'\n'F'";
    assert!(matches!(
        first_expr(hex_sql).kind,
        ExprKind::Literal(Literal::HexString(value)) if value == "AF"
    ));
    assert!(rusty_sql::roundtrip_ok(&parse_one(hex_sql)));
}

#[test]
fn string_continuation_requires_newline_without_block_comments() {
    for sql in [
        "SELECT 'foo' 'bar'",
        "SELECT E'foo'\nE'bar'",
        "SELECT $$foo$$\n'bar'",
        "SELECT 'foo' /* comment\n */ 'bar'",
        "SELECT 'foo'\n/* comment */ 'bar'",
    ] {
        assert!(parse_sql(sql).is_err(), "{sql}");
    }
}

#[test]
fn lexer_dollar_quoted_strings() {
    assert_eq!(
        kinds("$tag$hello 'world' $x$tag$"),
        vec![TokenKind::String("hello 'world' $x".into()), TokenKind::Eof,]
    );
    assert_eq!(
        kinds("$$abc$$"),
        vec![TokenKind::String("abc".into()), TokenKind::Eof]
    );
}

#[test]
fn lexer_parameter_versus_dollar_quote() {
    assert_eq!(
        kinds("$1 $$x$$"),
        vec![
            TokenKind::Parameter(1),
            TokenKind::String("x".into()),
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lexer_numbers() {
    assert_eq!(
        kinds("0 42 3.14 .5 1e10 1.5e-3 0xFF 0b101 0o17"),
        vec![
            TokenKind::Number("0".into()),
            TokenKind::Number("42".into()),
            TokenKind::Number("3.14".into()),
            TokenKind::Number(".5".into()),
            TokenKind::Number("1e10".into()),
            TokenKind::Number("1.5e-3".into()),
            TokenKind::Number("0xFF".into()),
            TokenKind::Number("0b101".into()),
            TokenKind::Number("0o17".into()),
            TokenKind::Eof,
        ]
    );
}

#[test]
fn decimal_literals_can_end_with_a_dot() {
    let sql = "1. 1.e2 1.e-2 1.e+2 1_000. .5";
    let tokens = lex(sql).expect("decimal literals");
    let expected = ["1.", "1.e2", "1.e-2", "1.e+2", "1_000.", ".5"];
    for (token, text) in tokens.iter().zip(expected) {
        assert_eq!(token.kind, TokenKind::Number(text.to_owned()));
        assert_eq!(token.span.text(sql), text);
    }

    for text in ["1.", "1.e2", "1.e-2", "1.e+2", "1_000."] {
        let sql = format!("SELECT {text}");
        assert!(matches!(
            first_expr(&sql).kind,
            ExprKind::Literal(Literal::Number(value)) if value == text
        ));
        assert!(rusty_sql::roundtrip_ok(&parse_one(&sql)), "{sql}");
        assert!(
            rusty_sql::parse_sql_recover(&sql).diagnostics.is_empty(),
            "{sql}"
        );
    }
    let expr = first_expr("SELECT 1.*2");
    let (op, left, _) = binary(&expr);
    assert_eq!(op, BinaryOp::Mul);
    assert!(matches!(
        &left.kind,
        ExprKind::Literal(Literal::Number(value)) if value == "1."
    ));
    assert!(matches!(
        first_expr("SELECT 1.::numeric").kind,
        ExprKind::Cast { .. }
    ));
    assert!(rusty_sql::roundtrip_ok(&parse_one("SELECT 1.*2")));
    assert!(rusty_sql::roundtrip_ok(&parse_one("SELECT 1.::numeric")));
}

#[test]
fn trailing_decimal_point_does_not_consume_range_dots() {
    assert_eq!(
        kinds("1..2"),
        vec![
            TokenKind::Number("1".into()),
            TokenKind::Punct(Punct::Dot),
            TokenKind::Number(".2".into()),
            TokenKind::Eof,
        ]
    );
    for sql in ["SELECT 1..2", "SELECT 1.e", "SELECT 1._2", "SELECT 1.foo"] {
        assert!(parse_sql(sql).is_err(), "{sql}");
    }
}

#[test]
fn lexer_operators() {
    assert_eq!(
        kinds("a <= b <> c || d"),
        vec![
            TokenKind::Ident("a".into()),
            TokenKind::Operator("<=".into()),
            TokenKind::Ident("b".into()),
            TokenKind::Operator("<>".into()),
            TokenKind::Ident("c".into()),
            TokenKind::Operator("||".into()),
            TokenKind::Ident("d".into()),
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lexer_splits_arithmetic_signs_but_preserves_custom_operators() {
    for (input, operators) in [
        ("*-", vec!["*", "-"]),
        ("+-", vec!["+", "-"]),
        ("=>-", vec!["=>", "-"]),
        ("**-", vec!["**", "-"]),
        ("*-+", vec!["*", "-", "+"]),
        ("++", vec!["+", "+"]),
        ("<>-", vec!["<>", "-"]),
        ("->-", vec!["->", "-"]),
        ("@>-", vec!["@>-"]),
        ("^-", vec!["^-"]),
        ("%-", vec!["%-"]),
        ("!=-", vec!["!=-"]),
    ] {
        let actual: Vec<_> = kinds(input)
            .into_iter()
            .filter_map(|kind| match kind {
                TokenKind::Operator(op) => Some(op),
                _ => None,
            })
            .collect();
        assert_eq!(actual, operators, "{input}");
    }
    let tokens = lex("x*-2").expect("lex");
    assert_eq!(tokens[1].span.text("x*-2"), "*");
    assert_eq!(tokens[2].span.text("x*-2"), "-");
}

#[test]
fn arithmetic_and_comparisons_accept_adjacent_unary_signs() {
    for (sql, expected) in [
        ("SELECT 4*-2", BinaryOp::Mul),
        ("SELECT 5+-2", BinaryOp::Add),
        ("SELECT 6/-2", BinaryOp::Div),
        ("SELECT 1>=-2", BinaryOp::GtEq),
        ("SELECT 1<>-2", BinaryOp::NotEq),
        ("SELECT 1**-2", BinaryOp::Other("**".to_owned())),
    ] {
        let expr = first_expr(sql);
        let (op, _, right) = binary(&expr);
        assert_eq!(op, expected, "{sql}");
        assert!(matches!(
            right.kind,
            ExprKind::Unary {
                op: UnaryOp::Minus,
                ..
            }
        ));
        assert!(rusty_sql::roundtrip_ok(&parse_one(sql)), "{sql}");
    }
    let expr = first_expr("SELECT 1@>-2");
    let (op, _, right) = binary(&expr);
    assert_eq!(op, BinaryOp::Other("@>-".to_owned()));
    assert!(matches!(
        &right.kind,
        ExprKind::Literal(Literal::Number(value)) if value == "2"
    ));

    let sql = "SELECT make_interval(days=>-2)";
    assert!(rusty_sql::roundtrip_ok(&parse_one(sql)));
    assert!(rusty_sql::parse_sql_recover(sql).diagnostics.is_empty());
}

#[test]
fn lexer_punctuation() {
    assert_eq!(
        kinds("()[],;. ::"),
        vec![
            TokenKind::Punct(Punct::LeftParen),
            TokenKind::Punct(Punct::RightParen),
            TokenKind::Punct(Punct::LeftBracket),
            TokenKind::Punct(Punct::RightBracket),
            TokenKind::Punct(Punct::Comma),
            TokenKind::Punct(Punct::Semicolon),
            TokenKind::Punct(Punct::Dot),
            TokenKind::Punct(Punct::DoubleColon),
            TokenKind::Eof,
        ]
    );
}

#[test]
fn lexer_spans_are_byte_offsets() {
    let tokens = lex("SELECT\n  x").expect("lex");
    assert_eq!(tokens[0].span, Span::new(0, 6));
    assert_eq!(tokens[1].span, Span::new(9, 10));
    assert_eq!(tokens[2].span, Span::new(10, 10));
    assert_eq!(tokens[1].span.text("SELECT\n  x"), "x");
}

#[test]
fn lexer_unicode_identifier_spans() {
    let tokens = lex("héllo").expect("lex");
    assert_eq!(tokens[0].kind, TokenKind::Ident("héllo".into()));
    assert_eq!(tokens[0].span, Span::new(0, 6));
}

#[test]
fn lexer_unterminated_string_is_an_error() {
    let error = lex("'abc").expect_err("must fail");
    assert_eq!(error.position, 0);
    assert!(error.message.contains("unterminated string literal"));
}

#[test]
fn lexer_unterminated_block_comment_is_an_error() {
    let error = lex("/* still open").expect_err("must fail");
    assert_eq!(error.position, 0);
    assert!(error.message.contains("unterminated block comment"));
}

#[test]
fn lexer_trailing_junk_after_number_is_an_error() {
    let error = lex("123abc").expect_err("must fail");
    assert!(error.message.contains("trailing junk"));
}

#[test]
fn lexer_zero_length_quoted_identifier_is_an_error() {
    let error = lex(r#""""#).expect_err("must fail");
    assert!(error.message.contains("zero-length delimited identifier"));
}

// ---------------------------------------------------------------------------
// Statement lists
// ---------------------------------------------------------------------------

#[test]
fn parse_empty_input() {
    assert!(parse_sql("").expect("parse").is_empty());
    assert!(parse_sql("  \n -- nothing\n").expect("parse").is_empty());
}

#[test]
fn parse_multiple_statements() {
    let statements = parse_sql("SELECT 1; SELECT 2;").expect("parse");
    assert_eq!(statements.len(), 2);
    assert!(matches!(statements[0], Statement::Select(_)));
    assert!(matches!(statements[1], Statement::Select(_)));
}

#[test]
fn parse_empty_statements_from_stray_semicolons() {
    let statements = parse_sql(";;").expect("parse");
    assert_eq!(statements.len(), 2);
    assert!(statements.iter().all(|s| matches!(s, Statement::Empty(_))));
}

#[test]
fn statement_spans_cover_source_text() {
    let select = select_stmt("SELECT 1");
    assert_eq!(select.span, Span::new(0, 8));
    let expr = first_expr("SELECT 1");
    assert_eq!(expr.span, Span::new(7, 8));
}

#[test]
fn values_body_and_set_operation_spans_include_keyword() {
    let sql = "/* prefix */ VALUES (1), (2) ORDER BY 1";
    let select = select_stmt(sql);
    assert_eq!(select.span.text(sql), "VALUES (1), (2) ORDER BY 1");
    assert_eq!(select.body.span().text(sql), "VALUES (1), (2)");

    let sql = "VALUES (1) UNION ALL VALUES (2)";
    let select = select_stmt(sql);
    let SelectBody::SetOp(set) = select.body else {
        panic!("expected set operation");
    };
    assert_eq!(set.span.text(sql), sql);
    assert_eq!(set.left.span().text(sql), "VALUES (1)");
    assert_eq!(set.right.span().text(sql), "VALUES (2)");
}

// ---------------------------------------------------------------------------
// Precedence
// ---------------------------------------------------------------------------

#[test]
fn precedence_multiplication_before_addition() {
    let expr = first_expr("SELECT 1+2*3");
    let (op, left, right) = binary(&expr);
    assert_eq!(op, BinaryOp::Add);
    assert!(matches!(&left.kind, ExprKind::Literal(Literal::Number(n)) if n == "1"));
    let (inner, _, _) = binary(right);
    assert_eq!(inner, BinaryOp::Mul);
}

#[test]
fn precedence_not_binds_above_and() {
    let expr = first_expr("SELECT NOT a AND b");
    let (op, left, right) = binary(&expr);
    assert_eq!(op, BinaryOp::And);
    assert!(matches!(
        &left.kind,
        ExprKind::Unary {
            op: UnaryOp::Not,
            ..
        }
    ));
    assert!(matches!(&right.kind, ExprKind::ColumnRef(_)));
}

#[test]
fn precedence_cast_binds_above_addition() {
    let expr = first_expr("SELECT a::int + 1");
    let (op, left, _) = binary(&expr);
    assert_eq!(op, BinaryOp::Add);
    assert!(matches!(&left.kind, ExprKind::Cast { .. }));
}

#[test]
fn precedence_unary_minus_binds_above_exponent() {
    // PostgreSQL parses `-2^2` as `(-2)^2`.
    let expr = first_expr("SELECT -2^2");
    let (op, left, right) = binary(&expr);
    assert_eq!(op, BinaryOp::Exp);
    assert!(matches!(
        &left.kind,
        ExprKind::Unary {
            op: UnaryOp::Minus,
            ..
        }
    ));
    assert!(matches!(&right.kind, ExprKind::Literal(Literal::Number(n)) if n == "2"));
}

#[test]
fn precedence_exponent_is_left_associative() {
    let expr = first_expr("SELECT 2^3^2");
    let (op, left, _) = binary(&expr);
    assert_eq!(op, BinaryOp::Exp);
    let (inner, _, _) = binary(left);
    assert_eq!(inner, BinaryOp::Exp);
}

#[test]
fn time_zone_is_left_associative() {
    let sql = "SELECT timestamp '2020-01-01 12:00' AT TIME ZONE 'America/New_York' AT TIME ZONE 'UTC'";
    let statement = parse_one(sql);
    let expr = first_expr(sql);
    let ExprKind::Function(outer) = &expr.kind else {
        panic!("expected outer timezone call");
    };
    assert_eq!(
        outer.name.parts.iter().map(Ident::as_str).collect::<Vec<_>>(),
        ["pg_catalog", "timezone"]
    );
    assert!(matches!(
        &outer.args[0],
        FunctionArg::Expr(Expr { kind: ExprKind::Literal(Literal::String(zone)), .. })
            if zone == "UTC"
    ));
    let FunctionArg::Expr(Expr {
        kind: ExprKind::Function(inner),
        span,
    }) = &outer.args[1] else {
        panic!("expected inner timezone call");
    };
    assert_eq!(
        inner.name.parts.iter().map(Ident::as_str).collect::<Vec<_>>(),
        ["pg_catalog", "timezone"]
    );
    assert!(matches!(
        &inner.args[0],
        FunctionArg::Expr(Expr { kind: ExprKind::Literal(Literal::String(zone)), .. })
            if zone == "America/New_York"
    ));
    assert_eq!(
        span.text(sql),
        "timestamp '2020-01-01 12:00' AT TIME ZONE 'America/New_York'"
    );
    assert!(rusty_sql::roundtrip_ok(&statement));
    assert!(rusty_sql::deparse_statement(&statement).contains("pg_catalog.timezone("));

    for sql in [
        "SELECT timestamp '2020-01-01 12:00' AT TIME ZONE 'UTC' AT TIME ZONE 'UTC' AT TIME ZONE 'UTC'",
        r#"SELECT timestamp '2020-01-01 12:00' AT TIME ZONE ('America/New_York'::text COLLATE "C") AT TIME ZONE 'UTC'"#,
    ] {
        assert!(rusty_sql::roundtrip_ok(&parse_one(sql)), "{sql}");
        assert!(
            rusty_sql::parse_sql_recover(sql).diagnostics.is_empty(),
            "{sql}"
        );
    }
}

#[test]
fn overlaps_syntax_binds_to_catalog_function() {
    let sql = "SELECT (a, b) OVERLAPS (c, d)";
    let expr = first_expr(sql);
    let ExprKind::Function(call) = &expr.kind else {
        panic!("expected overlaps call");
    };
    assert_eq!(
        call.name.parts.iter().map(Ident::as_str).collect::<Vec<_>>(),
        ["pg_catalog", "overlaps"]
    );
    for (argument, expected) in call.args.iter().zip(["a", "b", "c", "d"]) {
        assert!(matches!(
            argument,
            FunctionArg::Expr(Expr {
                kind: ExprKind::ColumnRef(ColumnRef { parts }),
                ..
            }) if parts.len() == 1 && parts[0].as_str() == expected
        ));
    }
    assert_eq!(call.args.len(), 4);
    assert_eq!(expr.span.text(sql), "(a, b) OVERLAPS (c, d)");
    let statement = parse_one(sql);
    assert!(rusty_sql::roundtrip_ok(&statement));
    assert!(rusty_sql::deparse_statement(&statement).contains("pg_catalog.overlaps("));

    for sql in [
        "SELECT ROW(a, b) OVERLAPS ROW(c, d)",
        "SELECT (timestamp '2024-01-01', interval '3 days') OVERLAPS \
         (timestamp '2024-01-03', interval '2 days')",
    ] {
        let ExprKind::Function(call) = first_expr(sql).kind else {
            panic!("expected overlaps call: {sql}");
        };
        assert_eq!(
            call.name.parts.iter().map(Ident::as_str).collect::<Vec<_>>(),
            ["pg_catalog", "overlaps"],
            "{sql}"
        );
        assert!(rusty_sql::roundtrip_ok(&parse_one(sql)), "{sql}");
        assert!(
            rusty_sql::parse_sql_recover(sql).diagnostics.is_empty(),
            "{sql}"
        );
    }

    let ExprKind::Function(call) = first_expr("SELECT public.overlaps(a, b, c, d)").kind else {
        panic!("expected explicit function call");
    };
    assert_eq!(
        call.name.parts.iter().map(Ident::as_str).collect::<Vec<_>>(),
        ["public", "overlaps"]
    );
}

#[test]
fn collation_and_time_zone_follow_postgresql_precedence() {
    let sql = r#"SELECT -'abc'::text COLLATE "C"::text"#;
    let expr = first_expr(sql);
    let ExprKind::Cast { expr, .. } = &expr.kind else {
        panic!("expected cast after collation");
    };
    let ExprKind::Collate { expr, .. } = &expr.kind else {
        panic!("expected collation around unary expression");
    };
    assert!(matches!(
        expr.kind,
        ExprKind::Unary {
            op: UnaryOp::Minus,
            ..
        }
    ));
    assert!(rusty_sql::roundtrip_ok(&parse_one(sql)));

    let expr = first_expr(r#"SELECT timestamp '2020-01-01' AT TIME ZONE 'UTC' COLLATE "C""#);
    let ExprKind::Function(call) = &expr.kind else {
        panic!("expected timezone call");
    };
    assert!(matches!(
        &call.args[0],
        FunctionArg::Expr(Expr {
            kind: ExprKind::Collate { .. },
            ..
        })
    ));

    let sql = "SELECT timestamp '2020-01-01 12:00' AT TIME ZONE - interval '1 hour'";
    let expr = first_expr(sql);
    let ExprKind::Function(call) = &expr.kind else {
        panic!("expected timezone call");
    };
    assert!(matches!(
        &call.args[0],
        FunctionArg::Expr(Expr {
            kind: ExprKind::Unary {
                op: UnaryOp::Minus,
                ..
            },
            ..
        })
    ));
    assert!(rusty_sql::roundtrip_ok(&parse_one(sql)));
    assert!(rusty_sql::parse_sql_recover(sql).diagnostics.is_empty());
}

#[test]
fn precedence_between_binds_above_and() {
    let expr = first_expr("SELECT a BETWEEN 1 AND 2 AND b");
    let (op, left, right) = binary(&expr);
    assert_eq!(op, BinaryOp::And);
    assert!(matches!(&left.kind, ExprKind::Between { .. }));
    assert!(matches!(&right.kind, ExprKind::ColumnRef(_)));
}

#[test]
fn comparison_operators_are_non_associative() {
    for sql in [
        "SELECT 1 < 2 < 3",
        "SELECT true = false = ANY (ARRAY[true])",
        "SELECT true = ANY (ARRAY[true]) = false = true",
    ] {
        let error = parse_sql(sql).expect_err("chained comparison must fail");
        assert_eq!(
            error.position,
            sql.rfind(['<', '=']).expect("comparison operator"),
            "{sql}"
        );
    }

    let expr = first_expr("SELECT (1 < 2) = true");
    let (op, left, _) = binary(&expr);
    assert_eq!(op, BinaryOp::Eq);
    assert!(matches!(&left.kind, ExprKind::Nested(_)));

    let expr = first_expr("SELECT 1 < 2 AND 3 < 4");
    let (op, left, right) = binary(&expr);
    assert_eq!(op, BinaryOp::And);
    assert_eq!(binary(left).0, BinaryOp::Lt);
    assert_eq!(binary(right).0, BinaryOp::Lt);
}

#[test]
fn empty_predicate_operands_are_rejected() {
    for sql in ["SELECT 1 IN ()", "SELECT 1 = ANY ()"] {
        assert!(parse_sql(sql).is_err(), "unexpectedly accepted {sql}");
    }
}

#[test]
fn quantified_comparisons_can_precede_comparisons() {
    let expr = first_expr("SELECT 1 = ANY (ARRAY[1]) = true");
    let (op, left, _) = binary(&expr);
    assert_eq!(op, BinaryOp::Eq);
    assert!(matches!(&left.kind, ExprKind::AnyAll(_)));

    let expr = first_expr("SELECT true = ANY (ARRAY[true]) = ANY (ARRAY[false])");
    let ExprKind::AnyAll(outer) = &expr.kind else {
        panic!("expected quantified comparison");
    };
    assert!(matches!(&outer.left.kind, ExprKind::AnyAll(_)));
}

#[test]
fn parentheses_preserve_grouping() {
    let expr = first_expr("SELECT (1+2)*3");
    let (op, left, _) = binary(&expr);
    assert_eq!(op, BinaryOp::Mul);
    match &left.kind {
        ExprKind::Nested(inner) => {
            let (inner_op, _, _) = binary(inner);
            assert_eq!(inner_op, BinaryOp::Add);
        }
        other => panic!("expected nested expression, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// SELECT
// ---------------------------------------------------------------------------

#[test]
fn select_with_join_group_order_limit() {
    let select = select_stmt(
        "SELECT DISTINCT t.a AS x, b.*, count(*) FROM t LEFT JOIN u ON t.id = u.id, v \
         WHERE t.a > 1 GROUP BY t.a HAVING count(*) > 2 \
         ORDER BY t.a DESC NULLS LAST LIMIT 10 OFFSET 5",
    );
    let body = match select.body {
        SelectBody::Simple(body) => *body,
        other => panic!("expected simple select, got {other:?}"),
    };
    let distinct = body.distinct.expect("distinct");
    assert!(distinct.on.is_none());
    assert_eq!(body.targets.len(), 3);
    assert_eq!(body.targets[0].alias.as_ref().map(Ident::as_str), Some("x"));
    assert!(matches!(
        body.targets[1].kind,
        SelectItemKind::Wildcard { qualifier: Some(_) }
    ));
    assert_eq!(body.from.len(), 2);
    assert_eq!(body.from[0].joins.len(), 1);
    assert_eq!(body.from[0].joins[0].kind, JoinKind::Left);
    assert!(matches!(
        body.from[0].joins[0].constraint,
        JoinConstraint::On(_)
    ));
    assert!(body.selection.is_some());
    assert_eq!(body.group_by.len(), 1);
    assert!(body.having.is_some());
    assert_eq!(select.order_by.len(), 1);
    assert_eq!(select.order_by[0].order, Some(SortOrder::Desc));
    assert_eq!(select.order_by[0].nulls, Some(NullsOrder::Last));
    assert!(select.limit.is_some());
    assert!(select.offset.is_some());
}

#[test]
fn select_distinct_on_and_wildcards() {
    let select = simple_select("SELECT DISTINCT ON (a, b) *, t.* FROM t");
    let distinct = select.distinct.expect("distinct");
    assert_eq!(distinct.on.expect("on list").len(), 2);
    assert!(matches!(
        select.targets[0].kind,
        SelectItemKind::Wildcard { qualifier: None }
    ));
    assert!(matches!(
        &select.targets[1].kind,
        SelectItemKind::Wildcard {
            qualifier: Some(name)
        } if name.parts.len() == 1
    ));
}

#[test]
fn qualified_names_accept_keyword_components() {
    for (sql, expected) in [
        ("SELECT t.select FROM t", vec!["t", "select"]),
        ("SELECT s.select.from FROM s", vec!["s", "select", "from"]),
        ("SELECT type.select FROM type", vec!["type", "select"]),
    ] {
        let expr = first_expr(sql);
        assert!(
            matches!(&expr.kind, ExprKind::ColumnRef(column) if column.parts.iter().map(Ident::as_str).collect::<Vec<_>>() == expected),
            "expected qualified column reference for {sql}: {expr:?}"
        );
    }

    let expr = first_expr("SELECT s.select(1)");
    assert!(matches!(
        &expr.kind,
        ExprKind::Function(call) if call.name.parts.iter().map(Ident::as_str).collect::<Vec<_>>() == ["s", "select"]
    ));

    let expr = first_expr("SELECT (t).select FROM t");
    assert!(matches!(&expr.kind, ExprKind::FieldAccess { .. }));

    let expr = first_expr(r#"SELECT t."Select" FROM t"#);
    assert!(matches!(
        &expr.kind,
        ExprKind::ColumnRef(column)
            if column.parts[1].as_str() == "Select" && column.parts[1].quoted
    ));
}

#[test]
fn qualified_wildcards_accept_keyword_components() {
    let select = simple_select("SELECT s.select.*, type.* FROM s.select, type");
    for (item, expected) in select
        .targets
        .iter()
        .zip([vec!["s", "select"], vec!["type"]])
    {
        assert!(matches!(
            &item.kind,
            SelectItemKind::Wildcard { qualifier: Some(name) }
                if name.parts.iter().map(Ident::as_str).collect::<Vec<_>>() == expected
        ));
    }
}

#[test]
fn keyword_qualified_names_survive_deparsing() {
    let sql = "SELECT s.select.*, t.from FROM s.select, t";
    let statement = parse_one(sql);
    let deparsed = rusty_sql::deparse_statement(&statement);
    let select = simple_select(&deparsed);
    assert!(matches!(
        &select.targets[0].kind,
        SelectItemKind::Wildcard { qualifier: Some(name) }
            if name.parts.iter().map(Ident::as_str).collect::<Vec<_>>() == ["s", "select"]
    ));
    assert!(matches!(
        &select.targets[1].kind,
        SelectItemKind::Expr(Expr { kind: ExprKind::ColumnRef(column), .. })
            if column.parts.iter().map(Ident::as_str).collect::<Vec<_>>() == ["t", "from"]
    ));
}

#[test]
fn select_subquery_in_from_and_join_using() {
    let select = simple_select("SELECT * FROM (SELECT 1 AS a) AS s JOIN u USING (id)");
    assert_eq!(select.from.len(), 1);
    assert!(matches!(
        select.from[0].relation,
        FromRelation::Subquery { .. }
    ));
    assert!(matches!(
        select.from[0].joins[0].constraint,
        JoinConstraint::Using(_)
    ));
}

#[test]
fn select_set_operations_follow_postgresql_precedence() {
    let select = select_stmt("SELECT 1 UNION SELECT 2 INTERSECT SELECT 3");
    match select.body {
        SelectBody::SetOp(op) => {
            assert_eq!(op.op, SetOperator::Union);
            assert!(!op.all);
            match op.right {
                SelectBody::SetOp(inner) => assert_eq!(inner.op, SetOperator::Intersect),
                other => panic!("expected INTERSECT on the right, got {other:?}"),
            }
        }
        other => panic!("expected set operation, got {other:?}"),
    }
}

#[test]
fn select_union_all_and_parenthesized_query() {
    let select = select_stmt("(SELECT 1) UNION ALL SELECT 2");
    match select.body {
        SelectBody::SetOp(op) => {
            assert!(op.all);
            assert!(matches!(op.left, SelectBody::Nested(_)));
        }
        other => panic!("expected set operation, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// INSERT / UPDATE / DELETE
// ---------------------------------------------------------------------------

#[test]
fn insert_values_on_conflict_returning() {
    let statement = parse_one(
        "INSERT INTO t (a, b) VALUES (1, 'x'), (2, DEFAULT) \
         ON CONFLICT (a) DO UPDATE SET b = excluded.b RETURNING a, b",
    );
    let insert = match statement {
        Statement::Insert(insert) => insert,
        other => panic!("expected INSERT, got {other:?}"),
    };
    assert_eq!(insert.columns.len(), 2);
    match insert.source {
        InsertSource::Values(rows) => assert_eq!(rows.len(), 2),
        other => panic!("expected VALUES, got {other:?}"),
    }
    let conflict = insert.on_conflict.expect("on conflict");
    assert!(matches!(conflict.target, Some(ConflictTarget::Columns(_))));
    assert!(matches!(conflict.action, ConflictAction::DoUpdate { .. }));
    assert_eq!(insert.returning.len(), 2);
}

#[test]
fn insert_select_source() {
    let insert = match parse_one("INSERT INTO t SELECT * FROM u") {
        Statement::Insert(insert) => insert,
        other => panic!("expected INSERT, got {other:?}"),
    };
    assert!(matches!(insert.source, InsertSource::Select(_)));
}

#[test]
fn insert_values_source_can_have_query_clauses() {
    let sql = "INSERT INTO t (v) VALUES (3), (1), (2) ORDER BY 1 LIMIT 2 RETURNING v";
    let statement = parse_one(sql);
    let Statement::Insert(insert) = &statement else {
        panic!("expected INSERT");
    };
    let InsertSource::Select(query) = &insert.source else {
        panic!("expected query source");
    };
    assert!(matches!(&query.body, SelectBody::Values { rows, .. } if rows.len() == 3));
    assert_eq!(query.order_by.len(), 1);
    assert!(query.limit.is_some());
    assert_eq!(insert.returning.len(), 1);
    assert!(rusty_sql::roundtrip_ok(&statement));
    assert!(rusty_sql::parse_sql_recover(sql).diagnostics.is_empty());

    let sql = "INSERT INTO t VALUES (3) UNION ALL SELECT 4 \
               ON CONFLICT DO NOTHING RETURNING v";
    let statement = parse_one(sql);
    let Statement::Insert(insert) = &statement else {
        panic!("expected INSERT");
    };
    let InsertSource::Select(query) = &insert.source else {
        panic!("expected query source");
    };
    assert!(matches!(
        &query.body,
        SelectBody::SetOp(set)
            if set.op == SetOperator::Union && set.all
                && matches!(set.left, SelectBody::Values { .. })
    ));
    assert!(insert.on_conflict.is_some());
    assert_eq!(insert.returning.len(), 1);
    assert!(rusty_sql::roundtrip_ok(&statement));
}

#[test]
fn insert_plain_values_keeps_values_source() {
    let statement = parse_one("INSERT INTO t VALUES (DEFAULT), (2)");
    let Statement::Insert(insert) = statement else {
        panic!("expected INSERT");
    };
    assert!(matches!(
        &insert.source,
        InsertSource::Values(rows) if rows.len() == 2 && matches!(rows[0][0].kind, ExprKind::Default)
    ));
}

#[test]
fn insert_accepts_parenthesized_query_sources() {
    for query in [
        "(SELECT 1)",
        "((SELECT 1) UNION SELECT 2)",
        "(VALUES (1), (2))",
        "(WITH q AS (SELECT 1) SELECT * FROM q)",
        "(TABLE source_table)",
    ] {
        let sql = format!("INSERT INTO target {query} ON CONFLICT DO NOTHING RETURNING *");
        let statement = parse_sql(&sql)
            .unwrap_or_else(|error| panic!("{sql}: {error}"))
            .remove(0);
        let Statement::Insert(insert) = &statement else {
            panic!("expected INSERT: {sql}");
        };
        assert!(insert.columns.is_empty(), "{sql}");
        assert!(matches!(insert.source, InsertSource::Select(_)), "{sql}");
        assert!(insert.on_conflict.is_some(), "{sql}");
        assert_eq!(insert.returning.len(), 1, "{sql}");
        assert!(rusty_sql::roundtrip_ok(&statement), "{sql}");
        let recovered = rusty_sql::parse_sql_recover(&sql);
        assert!(recovered.diagnostics.is_empty(), "{sql}");
    }
}

#[test]
fn insert_parentheses_still_parse_target_columns() {
    let statement = parse_one("INSERT INTO t (values, id) (SELECT 1, 2)");
    let Statement::Insert(insert) = statement else {
        panic!("expected INSERT");
    };
    assert_eq!(
        insert.columns.iter().map(Ident::as_str).collect::<Vec<_>>(),
        ["values", "id"]
    );
    assert!(matches!(insert.source, InsertSource::Select(_)));
}

#[test]
fn insert_default_values() {
    let insert = match parse_one("INSERT INTO t DEFAULT VALUES") {
        Statement::Insert(insert) => insert,
        other => panic!("expected INSERT, got {other:?}"),
    };
    assert_eq!(insert.source, InsertSource::DefaultValues);
}

#[test]
fn update_with_from_where_returning() {
    let update = match parse_one(
        "UPDATE t AS x SET a = 1, b = b + 1 FROM u WHERE x.id = u.id RETURNING *",
    ) {
        Statement::Update(update) => update,
        other => panic!("expected UPDATE, got {other:?}"),
    };
    assert_eq!(update.alias.as_ref().map(Ident::as_str), Some("x"));
    assert_eq!(update.assignments.len(), 2);
    assert_eq!(update.from.len(), 1);
    assert!(update.selection.is_some());
    assert_eq!(update.returning.len(), 1);
}

#[test]
fn delete_using_returning() {
    let delete = match parse_one("DELETE FROM t USING u WHERE t.id = u.id RETURNING t.id") {
        Statement::Delete(delete) => delete,
        other => panic!("expected DELETE, got {other:?}"),
    };
    assert_eq!(delete.using.len(), 1);
    assert!(delete.selection.is_some());
    assert_eq!(delete.returning.len(), 1);
}

// ---------------------------------------------------------------------------
// DDL and transactions
// ---------------------------------------------------------------------------

#[test]
fn create_table_with_constraints() {
    let statement = parse_one(
        "CREATE TEMP TABLE IF NOT EXISTS s.t ( \
             id INT PRIMARY KEY, \
             name VARCHAR(10) NOT NULL DEFAULT 'x', \
             ts TIMESTAMP(3) WITH TIME ZONE, \
             score NUMERIC(5,2) CHECK (score > 0), \
             CONSTRAINT uq UNIQUE (name), \
             FOREIGN KEY (id) REFERENCES other (id) ON DELETE CASCADE \
         )",
    );
    let create = match statement {
        Statement::CreateTable(create) => create,
        other => panic!("expected CREATE TABLE, got {other:?}"),
    };
    assert!(create.if_not_exists);
    assert!(create.temporary);
    assert_eq!(create.columns.len(), 4);
    assert!(matches!(
        create.columns[0].constraints[0].kind,
        ColumnConstraintKind::PrimaryKey
    ));
    assert_eq!(create.columns[1].type_name.modifiers.len(), 1);
    assert_eq!(
        create.columns[2].type_name.words,
        vec!["timestamp", "with", "time", "zone"]
    );
    assert_eq!(create.constraints.len(), 2);
    match &create.constraints[1].kind {
        TableConstraintKind::ForeignKey { references, .. } => {
            assert_eq!(references.on_delete, Some(ReferenceAction::Cascade));
        }
        other => panic!("expected foreign key, got {other:?}"),
    }
}

#[test]
fn create_index_with_expressions_and_predicate() {
    let statement = parse_one(
        "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS idx ON t USING btree \
         (a, lower(b) DESC NULLS FIRST) WHERE a > 0",
    );
    let index = match statement {
        Statement::CreateIndex(index) => index,
        other => panic!("expected CREATE INDEX, got {other:?}"),
    };
    assert!(index.unique);
    assert!(index.concurrently);
    assert!(index.if_not_exists);
    assert_eq!(index.method.as_ref().map(Ident::as_str), Some("btree"));
    assert_eq!(index.columns.len(), 2);
    assert_eq!(index.columns[1].order, Some(SortOrder::Desc));
    assert_eq!(index.columns[1].nulls, Some(NullsOrder::First));
    assert!(index.where_clause.is_some());
}

#[test]
fn drop_alter_and_truncate() {
    let statements = parse_sql(
        "DROP TABLE IF EXISTS a, b CASCADE; \
         ALTER TABLE IF EXISTS t ADD COLUMN c INT NOT NULL, DROP COLUMN d, RENAME COLUMN e TO f; \
         TRUNCATE TABLE a, b RESTART IDENTITY CASCADE",
    )
    .expect("parse");
    assert_eq!(statements.len(), 3);
    match &statements[0] {
        Statement::Drop(drop) => {
            assert!(drop.if_exists);
            assert_eq!(drop.names.len(), 2);
            assert!(drop.cascade);
        }
        other => panic!("expected DROP, got {other:?}"),
    }
    match &statements[1] {
        Statement::AlterTable(alter) => {
            assert!(alter.if_exists);
            assert_eq!(alter.actions.len(), 3);
            assert!(matches!(
                alter.actions[0],
                AlterTableAction::AddColumn { .. }
            ));
        }
        other => panic!("expected ALTER TABLE, got {other:?}"),
    }
    match &statements[2] {
        Statement::Truncate(truncate) => {
            assert_eq!(truncate.tables.len(), 2);
            assert_eq!(truncate.restart_identity, Some(true));
            assert!(truncate.cascade);
        }
        other => panic!("expected TRUNCATE, got {other:?}"),
    }
}

#[test]
fn transactions_and_savepoints() {
    let statements = parse_sql(
        "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY; \
         SAVEPOINT s1; ROLLBACK TO SAVEPOINT s1; RELEASE SAVEPOINT s1; COMMIT",
    )
    .expect("parse");
    assert_eq!(statements.len(), 5);
    match &statements[0] {
        Statement::Transaction(begin) => {
            assert_eq!(begin.kind, TransactionKind::Begin);
            assert_eq!(
                begin.modes,
                vec![
                    TransactionMode::IsolationLevel(IsolationLevel::Serializable),
                    TransactionMode::ReadOnly,
                ]
            );
        }
        other => panic!("expected BEGIN, got {other:?}"),
    }
    assert!(matches!(
        &statements[2],
        Statement::Transaction(TransactionStmt {
            kind: TransactionKind::RollbackTo,
            savepoint: Some(_),
            ..
        })
    ));
    assert!(matches!(
        &statements[4],
        Statement::Transaction(TransactionStmt {
            kind: TransactionKind::Commit,
            ..
        })
    ));
}

#[test]
fn set_and_show() {
    let statements = parse_sql(
        "SET LOCAL search_path TO public, app; SET TIME ZONE 'UTC'; SHOW TIME ZONE; SET x = DEFAULT",
    )
    .expect("parse");
    assert_eq!(statements.len(), 4);
    match &statements[0] {
        Statement::Set(set) => {
            assert!(set.local);
            assert_eq!(set.name.parts.len(), 1);
            match &set.value {
                SetValue::Values(values) => assert_eq!(values.len(), 2),
                other => panic!("expected values, got {other:?}"),
            }
        }
        other => panic!("expected SET, got {other:?}"),
    }
    match &statements[1] {
        Statement::Set(set) => {
            assert_eq!(set.name.parts.len(), 2);
            assert!(matches!(&set.value, SetValue::Values(values) if values.len() == 1));
        }
        other => panic!("expected SET, got {other:?}"),
    }
    match &statements[2] {
        Statement::Show(show) => match &show.target {
            ShowTarget::Name(name) => assert_eq!(name.parts.len(), 2),
            other => panic!("expected SHOW name, got {other:?}"),
        },
        other => panic!("expected SHOW, got {other:?}"),
    }
    match &statements[3] {
        Statement::Set(set) => assert_eq!(set.value, SetValue::Default),
        other => panic!("expected SET, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Utility statements
// ---------------------------------------------------------------------------

#[test]
fn explain_prepare_execute_deallocate() {
    let statements = parse_sql(
        "EXPLAIN (ANALYZE, VERBOSE, FORMAT JSON) SELECT 1; \
         PREPARE p (int, text) AS SELECT $1; \
         EXECUTE p (1, 'x'); DEALLOCATE p",
    )
    .expect("parse");
    assert_eq!(statements.len(), 4);
    match &statements[0] {
        Statement::Explain(explain) => {
            assert!(explain.analyze);
            assert!(explain.verbose);
            assert_eq!(explain.options.len(), 3);
            assert!(matches!(*explain.statement, Statement::Select(_)));
        }
        other => panic!("expected EXPLAIN, got {other:?}"),
    }
    match &statements[1] {
        Statement::Prepare(prepare) => assert_eq!(prepare.param_types.len(), 2),
        other => panic!("expected PREPARE, got {other:?}"),
    }
    match &statements[2] {
        Statement::Execute(execute) => assert_eq!(execute.params.len(), 2),
        other => panic!("expected EXECUTE, got {other:?}"),
    }
    assert!(matches!(
        &statements[3],
        Statement::Deallocate(DeallocateStmt {
            target: DeallocateTarget::Name(_),
            ..
        })
    ));
}

#[test]
fn copy_vacuum_analyze_comment() {
    let statements = parse_sql(
        "COPY t (a, b) FROM STDIN WITH (FORMAT csv, HEADER true); \
         VACUUM (FULL, ANALYZE) t (a); \
         ANALYZE VERBOSE t; \
         COMMENT ON COLUMN t.a IS 'hi'",
    )
    .expect("parse");
    assert_eq!(statements.len(), 4);
    match &statements[0] {
        Statement::Copy(copy) => {
            assert_eq!(copy.columns.len(), 2);
            assert_eq!(copy.direction, CopyDirection::From);
            assert_eq!(copy.target, CopyTarget::Stdin);
            assert_eq!(copy.options.len(), 2);
        }
        other => panic!("expected COPY, got {other:?}"),
    }
    match &statements[1] {
        Statement::Vacuum(vacuum) => {
            assert!(vacuum.full);
            assert!(vacuum.analyze);
            assert_eq!(vacuum.tables.len(), 1);
            assert_eq!(vacuum.tables[0].columns.len(), 1);
        }
        other => panic!("expected VACUUM, got {other:?}"),
    }
    match &statements[2] {
        Statement::Analyze(analyze) => {
            assert!(analyze.verbose);
            assert_eq!(analyze.tables.len(), 1);
        }
        other => panic!("expected ANALYZE, got {other:?}"),
    }
    match &statements[3] {
        Statement::Comment(comment) => {
            assert_eq!(comment.object_type, "COLUMN");
            assert_eq!(comment.object.parts.len(), 2);
            assert_eq!(comment.comment.as_deref(), Some("hi"));
        }
        other => panic!("expected COMMENT, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Expression forms
// ---------------------------------------------------------------------------

#[test]
fn case_and_conditional_functions() {
    let select = simple_select(
        "SELECT CASE a WHEN 1 THEN 'one' ELSE 'other' END, COALESCE(a, b), \
         NULLIF(a, b), GREATEST(1, 2), LEAST(1, 2)",
    );
    assert_eq!(select.targets.len(), 5);
    match &select.targets[0].kind {
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Case(case),
            ..
        }) => {
            assert!(case.operand.is_some());
            assert_eq!(case.whens.len(), 1);
            assert!(case.else_result.is_some());
        }
        other => panic!("expected CASE, got {other:?}"),
    }
    assert!(matches!(
        &select.targets[1].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Coalesce(_),
            ..
        })
    ));
    assert!(matches!(
        &select.targets[2].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::NullIf { .. },
            ..
        })
    ));
}

#[test]
fn array_and_row_constructors() {
    let select =
        simple_select("SELECT ARRAY[1, 2, ARRAY[3]], ARRAY(SELECT 1), ROW(1, 2), (1, 2), (1)");
    assert!(matches!(
        &select.targets[0].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Array(elements),
            ..
        }) if elements.len() == 3
    ));
    assert!(matches!(
        &select.targets[1].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::ArraySubquery(_),
            ..
        })
    ));
    assert!(matches!(
        &select.targets[2].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Row(_),
            ..
        })
    ));
    assert!(matches!(
        &select.targets[3].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Row(_),
            ..
        })
    ));
    assert!(matches!(
        &select.targets[4].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Nested(_),
            ..
        })
    ));
}

#[test]
fn any_all_and_some() {
    let select =
        simple_select("SELECT a = ANY (ARRAY[1,2]), b <> ALL (SELECT x FROM t), c = SOME (1)");
    let quantifiers: Vec<_> = select
        .targets
        .iter()
        .map(|item| match &item.kind {
            SelectItemKind::Expr(Expr {
                kind: ExprKind::AnyAll(any_all),
                ..
            }) => any_all.quantifier,
            other => panic!("expected ANY/ALL, got {other:?}"),
        })
        .collect();
    assert_eq!(
        quantifiers,
        vec![Quantifier::Any, Quantifier::All, Quantifier::Some]
    );
}

#[test]
fn like_escape_and_operator_forms() {
    let select =
        simple_select(r"SELECT a LIKE 'x%' ESCAPE '\', b NOT ILIKE 'y', c ~~ 'z', d !~~* 'w'");
    match &select.targets[0].kind {
        SelectItemKind::Expr(Expr {
            kind:
                ExprKind::Like {
                    escape,
                    case_insensitive,
                    negated,
                    ..
                },
            ..
        }) => {
            assert!(escape.is_some());
            assert!(!case_insensitive);
            assert!(!negated);
        }
        other => panic!("expected LIKE, got {other:?}"),
    }
    match &select.targets[1].kind {
        SelectItemKind::Expr(Expr {
            kind:
                ExprKind::Like {
                    case_insensitive,
                    negated,
                    ..
                },
            ..
        }) => {
            assert!(case_insensitive);
            assert!(negated);
        }
        other => panic!("expected ILIKE, got {other:?}"),
    }
    assert!(matches!(
        &select.targets[2].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Binary {
                op: BinaryOp::Like,
                ..
            },
            ..
        })
    ));
    assert!(matches!(
        &select.targets[3].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Binary {
                op: BinaryOp::NotILike,
                ..
            },
            ..
        })
    ));
}

#[test]
fn is_tests() {
    let select = simple_select(
        "SELECT a IS NULL, b IS NOT TRUE, c IS DISTINCT FROM d, \
         e IS NOT DISTINCT FROM f, g ISNULL, h NOTNULL",
    );
    assert!(matches!(
        &select.targets[0].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::IsNull { negated: false, .. },
            ..
        })
    ));
    assert!(matches!(
        &select.targets[1].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::IsBool {
                value: Some(true),
                negated: true,
                ..
            },
            ..
        })
    ));
    assert!(matches!(
        &select.targets[2].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::IsDistinctFrom { negated: false, .. },
            ..
        })
    ));
    assert!(matches!(
        &select.targets[3].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::IsDistinctFrom { negated: true, .. },
            ..
        })
    ));
    assert!(matches!(
        &select.targets[4].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::IsNull { negated: false, .. },
            ..
        })
    ));
    assert!(matches!(
        &select.targets[5].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::IsNull { negated: true, .. },
            ..
        })
    ));
}

#[test]
fn casts_subscripts_and_field_access() {
    let select = simple_select("SELECT a::int[], (b)[1], c[1:2], (d).x");
    match &select.targets[0].kind {
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Cast { type_name, .. },
            ..
        }) => assert_eq!(type_name.array_dims.len(), 1),
        other => panic!("expected cast, got {other:?}"),
    }
    assert!(matches!(
        &select.targets[1].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Subscript {
                is_slice: false,
                lower: Some(_),
                ..
            },
            ..
        })
    ));
    assert!(matches!(
        &select.targets[2].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Subscript { is_slice: true, .. },
            ..
        })
    ));
    assert!(matches!(
        &select.targets[3].kind,
        SelectItemKind::Expr(Expr {
            kind: ExprKind::FieldAccess { .. },
            ..
        })
    ));
}

#[test]
fn function_calls_with_distinct_order_and_filter() {
    let select = simple_select(
        "SELECT count(*), count(DISTINCT a), string_agg(a, ',' ORDER BY a) FILTER (WHERE a > 0)",
    );
    match &select.targets[0].kind {
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Function(call),
            ..
        }) => {
            assert!(call.star);
            assert!(call.args.is_empty());
        }
        other => panic!("expected function, got {other:?}"),
    }
    match &select.targets[1].kind {
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Function(call),
            ..
        }) => {
            assert!(call.distinct);
            assert_eq!(call.args.len(), 1);
        }
        other => panic!("expected function, got {other:?}"),
    }
    match &select.targets[2].kind {
        SelectItemKind::Expr(Expr {
            kind: ExprKind::Function(call),
            ..
        }) => {
            assert_eq!(call.order_by.len(), 1);
            assert!(call.filter.is_some());
        }
        other => panic!("expected function, got {other:?}"),
    }
}

#[test]
fn function_all_modifier_matches_default_semantics() {
    for sql in [
        "SELECT sum(ALL x) FROM t",
        "SELECT array_agg(ALL x ORDER BY x DESC) FROM t",
        "SELECT sum(ALL x) FILTER (WHERE x > 0) OVER () FROM t",
        "SELECT lower(ALL 'ABC')",
        "SELECT pg_catalog.substring(ALL 'abc', 1)",
    ] {
        let statement = parse_one(sql);
        let Statement::Select(select) = &statement else {
            panic!("expected SELECT: {sql}");
        };
        let SelectBody::Simple(select) = &select.body else {
            panic!("expected simple SELECT: {sql}");
        };
        assert!(matches!(
            &select.targets[0].kind,
            SelectItemKind::Expr(Expr { kind: ExprKind::Function(call), .. })
                if !call.distinct && !call.star && !call.args.is_empty()
        ));
        assert!(rusty_sql::roundtrip_ok(&statement), "{sql}");
    }

    let select = simple_select(
        "SELECT array_agg(ALL x ORDER BY x DESC), \
         sum(ALL x) FILTER (WHERE x > 0) OVER () FROM t",
    );
    let SelectItemKind::Expr(Expr {
        kind: ExprKind::Function(ordered),
        ..
    }) = &select.targets[0].kind
    else {
        panic!("expected ordered aggregate");
    };
    assert_eq!(ordered.order_by.len(), 1);
    assert_eq!(ordered.order_by[0].order, Some(SortOrder::Desc));
    let SelectItemKind::Expr(Expr {
        kind: ExprKind::Function(window),
        ..
    }) = &select.targets[1].kind
    else {
        panic!("expected window aggregate");
    };
    assert!(window.filter.is_some());
    assert!(window.over.is_some());

    let expr = first_expr("SELECT make_interval(ALL days => 1)");
    assert!(matches!(
        &expr.kind,
        ExprKind::Function(call)
            if call.args.len() == 7
                && matches!(&call.args[3], FunctionArg::Expr(Expr {
                    kind: ExprKind::Literal(Literal::Number(value)), ..
                }) if value == "1")
    ));
}

#[test]
fn function_all_modifier_requires_ordinary_arguments() {
    for sql in [
        "SELECT count(ALL *)",
        "SELECT count(ALL)",
        "SELECT count(DISTINCT ALL 1)",
        "SELECT concat(ALL VARIADIC ARRAY['a'])",
        "SELECT concat(ALL 'a', VARIADIC ARRAY['b'])",
        "SELECT make_interval(ALL)",
        "SELECT make_interval(ALL 1,)",
        "SELECT substring(ALL 'abc', 1)",
        "SELECT trim(ALL 'abc')",
    ] {
        assert!(parse_sql(sql).is_err(), "unexpectedly accepted {sql}");
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[test]
fn error_position_for_missing_operand() {
    let error = parse_sql("SELECT 1 +").expect_err("must fail");
    assert_eq!(error.position, 10);
    assert_eq!(error.near, "");
    assert_eq!(error.to_string(), "syntax error at end of input");
}

#[test]
fn error_position_for_unexpected_keyword() {
    let error = parse_sql("SELECT WHERE 1").expect_err("must fail");
    assert_eq!(error.position, 7);
    assert_eq!(error.near, "WHERE");
    assert_eq!(error.to_string(), r#"syntax error at or near "WHERE""#);
}

#[test]
fn error_for_unterminated_string_mentions_source() {
    let error = parse_sql("SELECT 'abc").expect_err("must fail");
    assert_eq!(error.position, 7);
    assert!(error.message.contains("unterminated string literal"));
    assert_eq!(
        error.to_string(),
        r#"unterminated string literal at or near "'abc""#
    );
}

// ---------------------------------------------------------------------------
// Robustness
// ---------------------------------------------------------------------------

#[test]
fn no_panic_on_random_ascii_strings() {
    let alphabet: &[u8] = b"abcXYZ0123 ()[],;.:'\"$/*-+=<>!~^%&|?\\\n\t_`@#";
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        state >> 33
    };
    for _ in 0..2000 {
        let len = (next() as usize) % 64;
        let mut input = String::new();
        for _ in 0..len {
            let index = (next() as usize) % alphabet.len();
            input.push(char::from(alphabet[index]));
        }
        let _ = parse_sql(&input);
    }
}
