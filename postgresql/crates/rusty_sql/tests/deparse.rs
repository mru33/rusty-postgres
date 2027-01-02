//! Tests for the deparser and its round-trip guarantee.

use rusty_sql::ast::*;
use rusty_sql::deparse::deparse_statement_with;
use rusty_sql::{
    DeparseOptions, KeywordCase, QuoteIdentifiers, deparse_statement, deparse_statements,
    parse_sql, roundtrip_ok,
};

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

const STATEMENT_FIXTURES: &[&str] = &[
    "SELECT 1",
    "SELECT DISTINCT ON (a) a AS x, t.* FROM t LEFT JOIN u ON t.id = u.id \
     WHERE a > 1 GROUP BY GROUPING SETS ((a), ()) HAVING count(*) > 1 \
     ORDER BY a USING < NULLS LAST LIMIT 10 OFFSET 2 \
     FOR UPDATE OF t NOWAIT",
    "SELECT 1 UNION ALL SELECT 2 INTERSECT SELECT 3",
    "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t) SELECT n FROM t",
    "SELECT sum(a) OVER (PARTITION BY b ORDER BY c ROWS BETWEEN 1 PRECEDING AND CURRENT ROW EXCLUDE TIES) \
     FROM t WINDOW w AS (ORDER BY a)",
    "SELECT * FROM t, LATERAL (SELECT t.a) AS s NATURAL JOIN u CROSS JOIN v",
    "INSERT INTO t (a, b) VALUES (1, 'x'), (2, DEFAULT) \
     ON CONFLICT (a) DO UPDATE SET b = excluded.b WHERE a > 0 RETURNING a, b",
    "INSERT INTO t DEFAULT VALUES",
    "INSERT INTO t SELECT * FROM u",
    "UPDATE t AS x SET a = 1, b = b + 1 FROM u WHERE x.id = u.id RETURNING *",
    "DELETE FROM t USING u WHERE t.id = u.id RETURNING t.id",
    "CREATE TEMP TABLE IF NOT EXISTS s.t (\
         id INT PRIMARY KEY, \
         name VARCHAR(10) NOT NULL DEFAULT 'x', \
         ts TIMESTAMP(3) WITH TIME ZONE, \
         CONSTRAINT uq UNIQUE (name), \
         FOREIGN KEY (id) REFERENCES other (id) ON DELETE CASCADE\
     ) USING heap WITH (fillfactor = 70) TABLESPACE ts PARTITION BY RANGE (id)",
    "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS idx ON t USING btree \
     (a, lower(b) DESC NULLS FIRST) WHERE a > 0",
    "DROP TABLE IF EXISTS a, b CASCADE",
    "ALTER TABLE IF EXISTS t ADD COLUMN c INT NOT NULL, DROP COLUMN d, RENAME COLUMN e TO f",
    "TRUNCATE TABLE a, b RESTART IDENTITY CASCADE",
    "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT s1",
    "RELEASE SAVEPOINT s1",
    "ROLLBACK TO SAVEPOINT s1",
    "SET LOCAL search_path TO public, app",
    "SET TIME ZONE 'UTC'",
    "SET x TO on",
    "SHOW TIME ZONE",
    "SHOW ALL",
    "EXPLAIN (ANALYZE, VERBOSE, FORMAT JSON) SELECT 1",
    "EXPLAIN ANALYZE SELECT 1",
    "COPY t (a, b) FROM STDIN WITH (FORMAT csv, HEADER true)",
    "COPY t TO STDOUT WITH CSV HEADER",
    "PREPARE p (int, text) AS SELECT $1",
    "EXECUTE p (1, 'x')",
    "DEALLOCATE p",
    "VACUUM (FULL, ANALYZE) t (a)",
    "ANALYZE VERBOSE t",
    "COMMENT ON COLUMN t.a IS 'hi'",
];

#[test]
fn every_statement_fixture_roundtrips() {
    for sql in STATEMENT_FIXTURES {
        roundtrip(sql);
    }
}

#[test]
fn empty_statement_roundtrips() {
    roundtrip(";");
    let statements = parse_sql(";;").expect("parse");
    assert_eq!(statements.len(), 2);
    for statement in &statements {
        assert!(roundtrip_ok(statement));
    }
}

#[test]
fn expression_zoo_roundtrips() {
    roundtrip(
        r"SELECT a IS NULL, b IS NOT TRUE, c IS DISTINCT FROM d, 
          e BETWEEN SYMMETRIC 1 AND 2, f NOT IN (1, 2), g IN (SELECT 1), 
          h LIKE 'x%' ESCAPE '\', CASE i WHEN 1 THEN 'a' ELSE 'b' END, 
          COALESCE(a, b), NULLIF(a, b), GREATEST(1, 2), LEAST(1, 2), 
          ARRAY[1, 2], ARRAY(SELECT 1), ROW(1, 2), (1, 2), (1), 
          (SELECT 1), EXISTS (SELECT 1), a = ANY (ARRAY[1]), b <> ALL (SELECT 1), 
          $1::int[], c[1], d[1:2], (e).f, 
          count(DISTINCT a ORDER BY b) FILTER (WHERE a > 0) OVER (PARTITION BY b), 
          INTERVAL '1' DAY TO SECOND(3), DATE '2020-01-01', 
          TIMESTAMP WITH TIME ZONE '2020-01-01', B'1010', X'ff', 
          U&'d\0061t', 1_000 FROM t",
    );
}

#[test]
fn select_set_operations_roundtrip_with_shape() {
    for sql in [
        "SELECT 1 UNION SELECT 2 INTERSECT SELECT 3",
        "SELECT 1 INTERSECT SELECT 2 UNION SELECT 3",
        "(SELECT 1 UNION SELECT 2) EXCEPT ALL SELECT 3",
    ] {
        roundtrip(sql);
    }
}

#[test]
fn with_recursive_deparses_recursive_keyword() {
    let statement = parse_one(
        "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t) SELECT n FROM t",
    );
    let text = deparse_statement(&statement);
    assert!(text.contains("RECURSIVE"), "{text}");
    assert!(
        text.contains("t (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t)"),
        "{text}"
    );
}

#[test]
fn window_frame_deparses_bounds() {
    let statement = parse_one(
        "SELECT sum(a) OVER (PARTITION BY b ORDER BY c ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t",
    );
    let text = deparse_statement(&statement);
    assert!(
        text.contains("ROWS BETWEEN 1 PRECEDING AND CURRENT ROW"),
        "{text}"
    );
}

#[test]
fn fetch_and_locking_deparse() {
    let statement = parse_one("SELECT * FROM t FETCH FIRST 5 ROWS ONLY FOR SHARE OF t SKIP LOCKED");
    let text = deparse_statement(&statement);
    assert!(text.contains("FETCH FIRST 5 ROWS ONLY"), "{text}");
    assert!(text.contains("FOR SHARE OF t SKIP LOCKED"), "{text}");
}

#[test]
fn create_table_clauses_deparse() {
    let statement = parse_one(
        "CREATE TABLE t (a int) USING heap WITH (fillfactor = 70) TABLESPACE ts \
         PARTITION BY RANGE (a)",
    );
    let text = deparse_statement(&statement);
    assert!(text.contains("USING heap"), "{text}");
    assert!(text.contains("WITH (fillfactor = 70)"), "{text}");
    assert!(text.contains("TABLESPACE ts"), "{text}");
    assert!(text.contains("PARTITION BY RANGE (a)"), "{text}");
}

#[test]
fn explain_options_deparse() {
    let statement = parse_one("EXPLAIN (ANALYZE, VERBOSE, FORMAT JSON) SELECT 1");
    let text = deparse_statement(&statement);
    assert_eq!(text, "EXPLAIN (ANALYZE, VERBOSE, FORMAT json) SELECT 1");
}

#[test]
fn copy_options_deparse() {
    let statement = parse_one("COPY t (a) FROM STDIN WITH (FORMAT csv, HEADER true)");
    let text = deparse_statement(&statement);
    assert_eq!(text, "COPY t (a) FROM STDIN WITH (FORMAT csv, HEADER true)");
}

#[test]
fn vacuum_flags_deparse() {
    let statement = parse_one("VACUUM (FULL, ANALYZE) t (a)");
    assert_eq!(deparse_statement(&statement), "VACUUM FULL ANALYZE t (a)");
}

#[test]
fn comment_deparses() {
    let statement = parse_one("COMMENT ON COLUMN t.a IS 'hi'");
    assert_eq!(
        deparse_statement(&statement),
        "COMMENT ON COLUMN t.a IS 'hi'"
    );
}

#[test]
fn transaction_modes_deparse() {
    let statement = parse_one("BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY");
    assert_eq!(
        deparse_statement(&statement),
        "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY"
    );
}

#[test]
fn set_and_show_deparse() {
    let statement = parse_one("SET LOCAL search_path TO public, app");
    assert_eq!(
        deparse_statement(&statement),
        "SET LOCAL search_path TO public, app"
    );
    let show = parse_one("SHOW TIME ZONE");
    assert_eq!(deparse_statement(&show), "SHOW time zone");
}

#[test]
fn insert_update_delete_deparse() {
    let insert =
        parse_one("INSERT INTO t (a, b) VALUES (1, 'x') ON CONFLICT (a) DO NOTHING RETURNING a");
    assert_eq!(
        deparse_statement(&insert),
        "INSERT INTO t (a, b) VALUES (1, 'x') ON CONFLICT (a) DO NOTHING RETURNING a"
    );
    let update = parse_one("UPDATE t AS x SET a = 1 FROM u WHERE x.id = u.id RETURNING *");
    assert_eq!(
        deparse_statement(&update),
        "UPDATE t AS x SET a = 1 FROM u WHERE x.id = u.id RETURNING *"
    );
    let delete = parse_one("DELETE FROM t USING u WHERE t.id = u.id");
    assert_eq!(
        deparse_statement(&delete),
        "DELETE FROM t USING u WHERE t.id = u.id"
    );
}

#[test]
fn quoted_identifiers_and_strings_deparse() {
    let statement = parse_one(
        r#"SELECT "MixedCase", "select", "has space", "has""quote", 'it''s', E'back\\slash' FROM "My Table""#,
    );
    let text = deparse_statement(&statement);
    assert!(text.contains(r#""MixedCase""#), "{text}");
    assert!(text.contains(r#""select""#), "{text}");
    assert!(text.contains(r#""has space""#), "{text}");
    assert!(text.contains(r#""has""quote""#), "{text}");
    assert!(text.contains("'it''s'"), "{text}");
    assert!(text.contains(r"E'back\\slash'"), "{text}");
    assert!(text.contains(r#""My Table""#), "{text}");
    assert!(roundtrip_ok(&statement));
}

#[test]
fn strings_with_newlines_roundtrip() {
    let statement = parse_one(r"SELECT E'line1\nline2'");
    let text = deparse_statement(&statement);
    assert!(text.contains("line1\nline2"), "{text:?}");
    assert!(roundtrip_ok(&statement));
}

#[test]
fn reserved_keywords_are_quoted() {
    let statement = parse_one(r#"SELECT "order", "group" FROM "table""#);
    let text = deparse_statement(&statement);
    assert!(text.contains(r#""order""#), "{text}");
    assert!(text.contains(r#""group""#), "{text}");
    assert!(text.contains(r#""table""#), "{text}");
}

#[test]
fn quote_identifiers_always() {
    let statement = parse_one("SELECT abc FROM t");
    let options = DeparseOptions {
        quote_identifiers: QuoteIdentifiers::Always,
        ..DeparseOptions::default()
    };
    assert_eq!(
        deparse_statement_with(&statement, &options),
        r#"SELECT "abc" FROM "t""#
    );
}

#[test]
fn keyword_case_lower_changes_keywords_only() {
    let statement = parse_one("SELECT Abc FROM t WHERE b IS NULL");
    let options = DeparseOptions {
        keyword_case: KeywordCase::Lower,
        ..DeparseOptions::default()
    };
    assert_eq!(
        deparse_statement_with(&statement, &options),
        "select abc from t where b is null"
    );
}

#[test]
fn pretty_select_golden() {
    let statement = parse_one("SELECT a, b FROM t WHERE a = 1 ORDER BY b");
    let options = DeparseOptions {
        max_line_width: 10,
        newline_before_select_list: true,
        ..DeparseOptions::default()
    };
    assert_eq!(
        deparse_statement_with(&statement, &options),
        "SELECT\n    a,\n    b\nFROM t\nWHERE a = 1\nORDER BY b"
    );
}

#[test]
fn pretty_select_without_newline_before_list_golden() {
    let statement = parse_one("SELECT a, b FROM t WHERE a = 1 ORDER BY b");
    let options = DeparseOptions {
        max_line_width: 10,
        newline_before_select_list: false,
        ..DeparseOptions::default()
    };
    assert_eq!(
        deparse_statement_with(&statement, &options),
        "SELECT a,\n    b\nFROM t\nWHERE a = 1\nORDER BY b"
    );
}

#[test]
fn pretty_join_golden() {
    let statement = parse_one("SELECT a FROM t LEFT JOIN u ON t.id = u.id");
    let options = DeparseOptions {
        max_line_width: 10,
        newline_before_select_list: true,
        ..DeparseOptions::default()
    };
    assert_eq!(
        deparse_statement_with(&statement, &options),
        "SELECT\n    a\nFROM t\n    LEFT JOIN u ON t.id = u.id"
    );
}

#[test]
fn indent_width_changes_pretty_output() {
    let statement = parse_one("SELECT a, b FROM t");
    let narrow = DeparseOptions {
        max_line_width: 5,
        indent_width: 2,
        newline_before_select_list: true,
        ..DeparseOptions::default()
    };
    let wide = DeparseOptions {
        indent_width: 8,
        ..narrow.clone()
    };
    let narrow_text = deparse_statement_with(&statement, &narrow);
    let wide_text = deparse_statement_with(&statement, &wide);
    assert!(narrow_text.contains("\n  a,"), "{narrow_text}");
    assert!(wide_text.contains("\n        a,"), "{wide_text}");
    assert_ne!(narrow_text, wide_text);
}

#[test]
fn compact_option_produces_one_line() {
    let statement = parse_one(
        "SELECT a, b, c FROM t LEFT JOIN u ON t.id = u.id WHERE a = 1 GROUP BY a ORDER BY b",
    );
    let text = deparse_statement_with(&statement, &DeparseOptions::compact());
    assert!(!text.contains('\n'), "{text}");
    let explicit = DeparseOptions {
        max_line_width: usize::MAX,
        ..DeparseOptions::default()
    };
    assert_eq!(text, deparse_statement_with(&statement, &explicit));
}

#[test]
fn max_line_width_switches_between_compact_and_pretty() {
    let statement = parse_one("SELECT a, b FROM t WHERE a = 1");
    let compact = DeparseOptions {
        max_line_width: usize::MAX,
        ..DeparseOptions::default()
    };
    let narrow = DeparseOptions {
        max_line_width: 5,
        ..DeparseOptions::default()
    };
    let compact_text = deparse_statement_with(&statement, &compact);
    let narrow_text = deparse_statement_with(&statement, &narrow);
    assert!(!compact_text.contains('\n'));
    assert!(narrow_text.contains('\n'));
}

#[test]
fn deparsing_is_deterministic() {
    let statement = parse_one("SELECT a, b FROM t WHERE a IN (1, 2) ORDER BY a DESC NULLS FIRST");
    let first = deparse_statement(&statement);
    let second = deparse_statement(&statement);
    assert_eq!(first, second);
    assert!(roundtrip_ok(&statement));
}

#[test]
fn comments_are_not_preserved() {
    let statement = parse_one("SELECT 1 -- trailing comment\n/* block comment */ FROM t");
    let text = deparse_statement(&statement);
    assert!(!text.contains("comment"), "{text}");
    assert_eq!(text, "SELECT 1 FROM t");
    assert!(roundtrip_ok(&statement));
}

#[test]
fn dollar_quoting_for_long_strings() {
    let statement = parse_one("SELECT 'a long string with ''quote'' inside'");
    let options = DeparseOptions {
        max_line_width: 5,
        ..DeparseOptions::default()
    };
    let text = deparse_statement_with(&statement, &options);
    assert!(
        text.contains("$q$a long string with 'quote' inside$q$"),
        "{text}"
    );
    let reparsed = parse_one(&text);
    assert_eq!(deparse_statement(&reparsed), deparse_statement(&statement));
}

#[test]
fn dollar_quoting_picks_a_unique_tag() {
    let statement = parse_one("SELECT 'prefix $q$ suffix with ''quote'''");
    let options = DeparseOptions {
        max_line_width: 5,
        ..DeparseOptions::default()
    };
    let text = deparse_statement_with(&statement, &options);
    assert!(
        text.contains("$q1$prefix $q$ suffix with 'quote'$q1$"),
        "{text}"
    );
    let _ = parse_one(&text);
}

#[test]
fn deparse_statements_joins_with_semicolons() {
    let statements = parse_sql("SELECT 1; SELECT 2").expect("parse");
    let text = deparse_statements(&statements);
    assert_eq!(text, "SELECT 1;\nSELECT 2;");
    let reparsed = parse_sql(&text).expect("reparse");
    assert_eq!(reparsed.len(), 2);
}

#[test]
fn deparse_statements_keeps_empty_statements() {
    let statements = parse_sql("; SELECT 1;;").expect("parse");
    let text = deparse_statements(&statements);
    let reparsed = parse_sql(&text).expect("reparse");
    assert_eq!(reparsed.len(), statements.len());
}

#[test]
fn interval_and_typed_literals_deparse() {
    let statement = parse_one(
        "SELECT INTERVAL '1' DAY TO SECOND(3), DATE '2020-01-01', \
         TIMESTAMP WITH TIME ZONE '2020-01-01'",
    );
    let text = deparse_statement(&statement);
    assert!(text.contains("INTERVAL '1' DAY TO SECOND(3)"), "{text}");
    assert!(text.contains("DATE '2020-01-01'"), "{text}");
    assert!(
        text.contains("TIMESTAMP WITH TIME ZONE '2020-01-01'"),
        "{text}"
    );
}

#[test]
fn typed_literal_modifiers_and_time_zone_types_roundtrip() {
    for (sql, expected) in [
        ("SELECT NUMERIC(5,2) '1.234'", "SELECT NUMERIC(5, 2) '1.234'"),
        (
            "SELECT TIMESTAMP(3) WITH TIME ZONE '2020-01-01 12:00:00.1236+00'",
            "SELECT TIMESTAMP(3) WITH TIME ZONE '2020-01-01 12:00:00.1236+00'",
        ),
        (
            "SELECT TIME(2) WITHOUT TIME ZONE '12:00:00.1234'",
            "SELECT TIME(2) WITHOUT TIME ZONE '12:00:00.1234'",
        ),
        (
            "SELECT TIME(2) WITH TIME ZONE '12:00:00.1234+00'",
            "SELECT TIME(2) WITH TIME ZONE '12:00:00.1234+00'",
        ),
        (
            "SELECT TIMESTAMP(3) '2020-01-01 12:00:00.1236'",
            "SELECT TIMESTAMP(3) '2020-01-01 12:00:00.1236'",
        ),
        (
            "SELECT '2020-01-01'::timestamp(3) with time zone",
            "SELECT '2020-01-01'::timestamp(3) with time zone",
        ),
        (
            "SELECT '12:00:00+00'::time(2) with time zone",
            "SELECT '12:00:00+00'::time(2) with time zone",
        ),
    ] {
        let statement = parse_one(sql);
        assert_eq!(deparse_statement(&statement), expected, "{sql}");
        assert!(roundtrip_ok(&statement), "{sql}");
    }

    let statement = parse_one(
        "CREATE TABLE events (created_at timestamp(3) without time zone, \
         hours time(2) with time zone[])",
    );
    let text = deparse_statement(&statement);
    assert!(text.contains("timestamp(3) without time zone"), "{text}");
    assert!(text.contains("time(2) with time zone[]"), "{text}");
    assert!(roundtrip_ok(&statement));

    let options = DeparseOptions {
        keyword_case: KeywordCase::Lower,
        ..DeparseOptions::default()
    };
    let statement = parse_one("SELECT TIMESTAMP(3) WITH TIME ZONE '2020-01-01'");
    assert_eq!(
        deparse_statement_with(&statement, &options),
        "select timestamp(3) with time zone '2020-01-01'"
    );
}

#[test]
fn bit_hex_and_unicode_literals_deparse() {
    let statement = parse_one(r"SELECT B'1010', X'ff', U&'d\0061t'");
    let text = deparse_statement(&statement);
    assert!(text.contains("B'1010'"), "{text}");
    assert!(text.contains("X'ff'"), "{text}");
    assert!(text.contains("'dat'"), "{text}");
}

#[test]
fn numeric_underscores_deparse_verbatim() {
    let statement = parse_one("SELECT 1_000_000, 0xFF_FF");
    let text = deparse_statement(&statement);
    assert!(text.contains("1_000_000"), "{text}");
    assert!(text.contains("0xFF_FF"), "{text}");
}

#[test]
fn wildcard_and_alias_deparse() {
    let statement = parse_one("SELECT t.*, a AS x FROM t");
    let text = deparse_statement(&statement);
    assert_eq!(text, "SELECT t.*, a AS x FROM t");
    match parse_one("SELECT t.* FROM t") {
        Statement::Select(select) => match select.body {
            SelectBody::Simple(body) => assert!(matches!(
                body.targets[0].kind,
                SelectItemKind::Wildcard { qualifier: Some(_) }
            )),
            other => panic!("expected simple select, got {other:?}"),
        },
        other => panic!("expected SELECT, got {other:?}"),
    }
}

#[test]
fn case_expression_deparses() {
    let statement = parse_one("SELECT CASE a WHEN 1 THEN 'one' ELSE 'other' END");
    assert_eq!(
        deparse_statement(&statement),
        "SELECT CASE a WHEN 1 THEN 'one' ELSE 'other' END"
    );
}

#[test]
fn cast_subscript_and_field_access_deparse() {
    let statement = parse_one("SELECT a::int[], c[1:2], (d).x");
    assert_eq!(
        deparse_statement(&statement),
        "SELECT a::int[], c[1:2], (d).x"
    );
}

#[test]
fn any_all_deparses_left_operand() {
    let statement = parse_one("SELECT a = ANY (ARRAY[1]), b <> ALL (SELECT 1)");
    let text = deparse_statement(&statement);
    assert!(text.contains("a = ANY (ARRAY[1])"), "{text}");
    assert!(
        text.contains("b <> ALL ((SELECT 1))") || text.contains("b <> ALL (SELECT 1)"),
        "{text}"
    );
}

#[test]
fn grouping_sets_deparse() {
    let statement =
        parse_one("SELECT a FROM t GROUP BY GROUPING SETS ((a), ()), ROLLUP (b), CUBE (c)");
    let text = deparse_statement(&statement);
    assert!(
        text.contains("GROUP BY GROUPING SETS ((a), ()), ROLLUP (b), CUBE (c)"),
        "{text}"
    );
}
