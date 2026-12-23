//! Tests for structured diagnostics and error recovery.

use rusty_sql::ast::{ExprKind, SelectBody, SelectItemKind, Statement};
use rusty_sql::{Diagnostic, ERROR_BUDGET, Span, SpanLabel, parse_sql, parse_sql_recover};

#[test]
fn diagnostic_render_places_caret() {
    let source = "SELECT FROM t";
    let diagnostic = Diagnostic::error("42601", "syntax error at or near \"FROM\"")
        .with_span(SpanLabel::primary(Span::new(7, 11)).with_label("FROM"))
        .with_source(source);
    let rendered = diagnostic.render();
    assert!(rendered.starts_with("ERROR: syntax error"), "{rendered}");
    assert!(rendered.contains("LINE 1: SELECT FROM t"), "{rendered}");
    let caret = rendered
        .lines()
        .find(|line| line.contains('^'))
        .expect("caret line");
    assert_eq!(caret.find('^'), Some(7), "{rendered}");
}

#[test]
fn diagnostic_render_multiple_spans() {
    let source = "SELECT a\nFROM t";
    let diagnostic = Diagnostic::error("42601", "two problems")
        .with_span(SpanLabel::primary(Span::new(7, 8)).with_label("a"))
        .with_span(SpanLabel::new(Span::new(9, 13)).with_label("FROM"))
        .with_source(source);
    let rendered = diagnostic.render();
    assert!(rendered.contains("LINE 1: SELECT a"), "{rendered}");
    assert!(rendered.contains("LINE 2: FROM t"), "{rendered}");
    assert_eq!(rendered.matches('^').count(), 5, "{rendered}");
}

#[test]
fn diagnostic_plain_text_is_json_ish() {
    let diagnostic = Diagnostic::error("42601", "syntax error")
        .with_span(SpanLabel::primary(Span::new(0, 3)).with_label("bad"))
        .with_child(Diagnostic::notice("00000", "child message"))
        .with_suggestion("try again");
    let text = diagnostic.to_plain_text();
    assert!(text.contains(r#"code: "42601""#), "{text}");
    assert!(text.contains("level: ERROR"), "{text}");
    assert!(text.contains(r#"message: "syntax error""#), "{text}");
    assert!(text.contains("SpanLabel { start: 0, end: 3"), "{text}");
    assert!(text.contains("child message"), "{text}");
    assert!(text.contains(r#""try again""#), "{text}");
}

#[test]
fn parse_error_converts_to_diagnostic() {
    let source = "SELECT FROM t";
    let error = parse_sql(source).expect_err("must fail");
    let diagnostic = Diagnostic::from(error).with_source(source);
    assert_eq!(diagnostic.code, "42601");
    assert!(diagnostic.message.contains("syntax error"));
    assert!(diagnostic.render().contains("LINE 1: SELECT FROM t"));
}

#[test]
fn diagnostic_display_matches_render() {
    let diagnostic = Diagnostic::error("42601", "syntax error")
        .with_span(SpanLabel::primary(Span::new(0, 1)))
        .with_source("x");
    assert_eq!(diagnostic.to_string(), diagnostic.render().trim_end());
}

#[test]
fn recovery_records_diagnostics_and_continues() {
    let result = parse_sql_recover("SELECT FROM t; BROKEN; SELECT 2");
    assert!(result.diagnostics.len() >= 2, "{result:?}");
    assert!(
        result
            .statements
            .iter()
            .any(|statement| matches!(statement, Statement::Error(_))),
        "{result:?}"
    );
    let selects = result
        .statements
        .iter()
        .filter(|statement| matches!(statement, Statement::Select(_)))
        .count();
    assert!(selects >= 2, "{result:?}");
}

#[test]
fn recovery_inserts_error_expression_nodes() {
    let result = parse_sql_recover("SELECT a, , b FROM t");
    assert_eq!(result.diagnostics.len(), 1, "{result:?}");
    let select = match &result.statements[0] {
        Statement::Select(select) => select,
        other => panic!("expected SELECT, got {other:?}"),
    };
    let body = match &select.body {
        SelectBody::Simple(body) => body,
        other => panic!("expected simple select, got {other:?}"),
    };
    assert_eq!(body.targets.len(), 3);
    assert!(matches!(
        &body.targets[1].kind,
        SelectItemKind::Expr(expr) if expr.kind == ExprKind::Error
    ));
}

#[test]
fn recovery_error_budget_is_enforced() {
    let sql = "SELECT FROM t;".repeat(ERROR_BUDGET + 10);
    let result = parse_sql_recover(&sql);
    assert_eq!(
        result.diagnostics.len(),
        ERROR_BUDGET + 1,
        "{}",
        result.diagnostics.len()
    );
    assert_eq!(
        result.diagnostics.last().map(|d| d.message.as_str()),
        Some("too many errors")
    );
}

#[test]
fn recovery_keeps_later_statements() {
    let result = parse_sql_recover("SELECT FROM t; SELECT 2");
    let last = result.statements.last().expect("statement");
    match last {
        Statement::Select(select) => match &select.body {
            SelectBody::Simple(body) => assert!(matches!(
                &body.targets[0].kind,
                SelectItemKind::Expr(expr)
                    if matches!(expr.kind, ExprKind::Literal(_))
            )),
            other => panic!("expected simple select, got {other:?}"),
        },
        other => panic!("expected SELECT, got {other:?}"),
    }
}

#[test]
fn recovery_stops_at_semicolon_and_reports_positions() {
    let result = parse_sql_recover("SELECT 1 + ; SELECT 2");
    assert_eq!(result.diagnostics.len(), 1, "{result:?}");
    assert_eq!(result.diagnostics[0].code, "42601");
    assert!(result.diagnostics[0].render().contains("LINE 1:"));
}
