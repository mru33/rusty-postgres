//! End-to-end tests for the PL/pgSQL engine through its public API.

use std::time::Duration;

use rusty_plpgsql::{
    MemorySpi, ParamDef, PlpgsqlError, PlpgsqlFunction, Spi, SpiError, SpiPlan, SpiResult,
};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_INT4, OID_TEXT};

fn compile(source: &str, return_type: u32) -> PlpgsqlFunction {
    PlpgsqlFunction::compile(source, &[], return_type).expect("function compiles")
}

fn run(source: &str) -> Datum {
    let mut function = compile(source, OID_INT4);
    let mut spi = MemorySpi::new();
    function.call(&[], &mut spi).expect("function runs").value
}

fn run_text(source: &str) -> Datum {
    let mut function = compile(source, OID_TEXT);
    let mut spi = MemorySpi::new();
    function.call(&[], &mut spi).expect("function runs").value
}

fn run_error(source: &str) -> PlpgsqlError {
    let mut function = compile(source, OID_INT4);
    let mut spi = MemorySpi::new();
    function.call(&[], &mut spi).expect_err("function fails")
}

fn items_spi() -> MemorySpi {
    let mut spi = MemorySpi::new();
    spi.create_table("items", &[("id", OID_INT4), ("name", OID_TEXT)]);
    spi.insert_row("items", vec![Datum::Int4(2), Datum::Text("b".into())])
        .unwrap();
    spi.insert_row("items", vec![Datum::Int4(1), Datum::Text("a".into())])
        .unwrap();
    spi
}

fn run_with_spi(source: &str, spi: &mut MemorySpi) -> Datum {
    let mut function = compile(source, OID_INT4);
    function.call(&[], spi).expect("function runs").value
}

// -- blocks and variables --------------------------------------------------

#[test]
fn block_returns_a_constant() {
    assert_eq!(run("BEGIN RETURN 42; END"), Datum::Int4(42));
}

#[test]
fn declarations_with_initializers_and_defaults() {
    let value = run("DECLARE
             x int := 2;
             y int DEFAULT 3;
         BEGIN
             RETURN x + y;
         END");
    assert_eq!(value, Datum::Int4(5));
}

#[test]
fn nested_blocks_shadow_outer_variables() {
    let value = run("DECLARE
             x int := 1;
         BEGIN
             DECLARE
                 x int := 10;
             BEGIN
                 x := x + 1;
             END;
             RETURN x;
         END");
    assert_eq!(value, Datum::Int4(1));
}

#[test]
fn assignment_and_arithmetic() {
    assert_eq!(
        run("DECLARE x int; BEGIN x := 2 * 3 + 4; RETURN x; END"),
        Datum::Int4(10)
    );
}

#[test]
fn alias_for_parameter() {
    let mut function = PlpgsqlFunction::compile_with_params(
        "DECLARE a ALIAS FOR $1; BEGIN RETURN a + 1; END",
        &[ParamDef::new("p", OID_INT4)],
        OID_INT4,
    )
    .unwrap();
    let mut spi = MemorySpi::new();
    let result = function.call(&[Datum::Int4(41)], &mut spi).unwrap();
    assert_eq!(result.value, Datum::Int4(42));
}

#[test]
fn not_null_variable_rejects_null() {
    let value = run("DECLARE x int NOT NULL := 1;
         BEGIN
             x := NULL;
             RETURN 0;
         EXCEPTION WHEN null_value_not_allowed THEN RETURN 1;
         END");
    assert_eq!(value, Datum::Int4(1));
}

#[test]
fn percent_type_resolves_to_column_type() {
    let mut spi = items_spi();
    assert_eq!(
        run_with_spi(
            "DECLARE
                 v items.id%TYPE;
             BEGIN
                 v := 7;
                 RETURN v;
             END",
            &mut spi
        ),
        Datum::Int4(7)
    );
}

#[test]
fn percent_rowtype_records_columns() {
    let mut spi = items_spi();
    let value = run_with_spi(
        "DECLARE
             r items%ROWTYPE;
         BEGIN
             SELECT id, name INTO r FROM items WHERE id = 1;
             RETURN r.id;
         END",
        &mut spi,
    );
    assert_eq!(value, Datum::Int4(1));
}

// -- control flow ----------------------------------------------------------

#[test]
fn if_elsif_else() {
    let value = run("DECLARE x int := 5;
         BEGIN
             IF x > 10 THEN RETURN 1;
             ELSIF x > 3 THEN RETURN 2;
             ELSE RETURN 3;
             END IF;
         END");
    assert_eq!(value, Datum::Int4(2));
}

#[test]
fn null_condition_takes_the_else_branch() {
    let value = run("DECLARE x int;
         BEGIN
             IF x THEN RETURN 1; ELSE RETURN 0; END IF;
         END");
    assert_eq!(value, Datum::Int4(0));
}

#[test]
fn searched_case_statement() {
    let value = run("DECLARE x int := 2;
         BEGIN
             CASE
                 WHEN x = 1 THEN RETURN 1;
                 WHEN x = 2 THEN RETURN 2;
                 ELSE RETURN 3;
             END CASE;
         END");
    assert_eq!(value, Datum::Int4(2));
}

#[test]
fn simple_case_statement() {
    let value = run("DECLARE x int := 2;
         BEGIN
             CASE x
                 WHEN 1 THEN RETURN 1;
                 WHEN 2 THEN RETURN 2;
                 ELSE RETURN 3;
             END CASE;
         END");
    assert_eq!(value, Datum::Int4(2));
}

#[test]
fn case_without_match_raises() {
    let error = run_error(
        "DECLARE x int := 9;
         BEGIN
             CASE x WHEN 1 THEN NULL; END CASE;
             RETURN 0;
         END",
    );
    assert_eq!(error.sqlstate, "20000");
}

// -- loops -----------------------------------------------------------------

#[test]
fn loop_with_exit_when() {
    let value = run("DECLARE i int := 0;
         BEGIN
             LOOP
                 i := i + 1;
                 EXIT WHEN i >= 3;
             END LOOP;
             RETURN i;
         END");
    assert_eq!(value, Datum::Int4(3));
}

#[test]
fn continue_skips_odd_iterations() {
    let value = run("DECLARE i int := 0; total int := 0;
         BEGIN
             LOOP
                 i := i + 1;
                 EXIT WHEN i > 5;
                 CONTINUE WHEN i % 2 = 0;
                 total := total + i;
             END LOOP;
             RETURN total;
         END");
    assert_eq!(value, Datum::Int4(9));
}

#[test]
fn labeled_exit_leaves_outer_loop() {
    let value = run("DECLARE total int := 0;
         BEGIN
             <<outer>>
             FOR i IN 1..3 LOOP
                 FOR j IN 1..3 LOOP
                     EXIT outer WHEN i * j = 4;
                     total := total + 1;
                 END LOOP;
             END LOOP outer;
             RETURN total;
         END");
    assert_eq!(value, Datum::Int4(4));
}

#[test]
fn while_loop() {
    let value = run("DECLARE i int := 0;
         BEGIN
             WHILE i < 3 LOOP
                 i := i + 1;
             END LOOP;
             RETURN i;
         END");
    assert_eq!(value, Datum::Int4(3));
}

#[test]
fn for_range_sum() {
    let value = run("DECLARE total int := 0;
         BEGIN
             FOR i IN 1..10 LOOP
                 total := total + i;
             END LOOP;
             RETURN total;
         END");
    assert_eq!(value, Datum::Int4(55));
}

#[test]
fn for_range_reverse() {
    let value = run("DECLARE total int := 0;
         BEGIN
             FOR i IN REVERSE 3..1 LOOP
                 total := total * 10 + i;
             END LOOP;
             RETURN total;
         END");
    assert_eq!(value, Datum::Int4(321));
}

#[test]
fn for_range_with_step() {
    let value = run("DECLARE total int := 0;
         BEGIN
             FOR i IN 1..10 BY 3 LOOP
                 total := total + i;
             END LOOP;
             RETURN total;
         END");
    assert_eq!(value, Datum::Int4(22));
}

#[test]
fn for_range_rejects_zero_step() {
    let error = run_error(
        "BEGIN
             FOR i IN 1..3 BY 0 LOOP
                 NULL;
             END LOOP;
             RETURN 0;
         END",
    );
    assert_eq!(error.sqlstate, "22023");
}

#[test]
fn for_over_query_and_record_fields() {
    let mut spi = items_spi();
    let value = run_with_spi(
        "DECLARE total int := 0;
         BEGIN
             FOR r IN SELECT id FROM items ORDER BY id LOOP
                 total := total + r.id;
             END LOOP;
             RETURN total;
         END",
        &mut spi,
    );
    assert_eq!(value, Datum::Int4(3));
}

#[test]
fn foreach_array() {
    let value = run("DECLARE total int := 0;
         BEGIN
             FOREACH v IN ARRAY ARRAY[1, 2, 3] LOOP
                 total := total + v;
             END LOOP;
             RETURN total;
         END");
    assert_eq!(value, Datum::Int4(6));
}

#[test]
fn loop_iteration_limit_is_enforced() {
    let mut function = compile("BEGIN LOOP NULL; END LOOP; END", OID_INT4).with_max_iterations(5);
    let mut spi = MemorySpi::new();
    let error = function.call(&[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "54001");
}

// -- SQL through SPI -------------------------------------------------------

#[test]
fn select_into_assigns_one_row() {
    let mut spi = items_spi();
    let value = run_with_spi(
        "DECLARE v int;
         BEGIN
             SELECT id INTO v FROM items WHERE id = 2;
             RETURN v;
         END",
        &mut spi,
    );
    assert_eq!(value, Datum::Int4(2));
}

#[test]
fn select_into_strict_without_rows_raises() {
    let mut spi = items_spi();
    let mut function = compile(
        "DECLARE v int;
         BEGIN
             SELECT id INTO STRICT v FROM items WHERE id = 99;
             RETURN v;
         END",
        OID_INT4,
    );
    let error = function.call(&[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "P0002");
}

#[test]
fn select_into_strict_with_many_rows_raises() {
    let mut spi = items_spi();
    let mut function = compile(
        "DECLARE v int;
         BEGIN
             SELECT id INTO STRICT v FROM items;
             RETURN v;
         END",
        OID_INT4,
    );
    let error = function.call(&[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "P0003");
}

#[test]
fn select_into_without_strict_takes_the_first_row() {
    let mut spi = items_spi();
    let value = run_with_spi(
        "DECLARE v int;
         BEGIN
             SELECT id INTO v FROM items ORDER BY id;
             RETURN v;
         END",
        &mut spi,
    );
    assert_eq!(value, Datum::Int4(1));
}

#[test]
fn perform_sets_found() {
    assert_eq!(
        run("BEGIN PERFORM 1; IF FOUND THEN RETURN 1; ELSE RETURN 0; END IF; END"),
        Datum::Int4(1)
    );
    assert_eq!(
        run("BEGIN PERFORM 1 WHERE false; IF FOUND THEN RETURN 1; ELSE RETURN 0; END IF; END"),
        Datum::Int4(0)
    );
}

#[test]
fn get_diagnostics_row_count() {
    let mut spi = items_spi();
    let value = run_with_spi(
        "DECLARE v int; n int;
         BEGIN
             SELECT id INTO v FROM items WHERE id = 2;
             GET DIAGNOSTICS n = ROW_COUNT;
             RETURN n;
         END",
        &mut spi,
    );
    assert_eq!(value, Datum::Int4(1));
}

#[test]
fn insert_visible_to_later_select() {
    let mut spi = MemorySpi::new();
    spi.create_table("log", &[("value", OID_INT4)]);
    let value = run_with_spi(
        "DECLARE total int := 0;
         BEGIN
             INSERT INTO log VALUES (10);
             INSERT INTO log VALUES (20);
             SELECT value INTO total FROM log WHERE value = 20;
             RETURN total;
         END",
        &mut spi,
    );
    assert_eq!(value, Datum::Int4(20));
    assert_eq!(spi.rows("log").unwrap().len(), 2);
}

#[test]
fn dynamic_execute_into() {
    assert_eq!(
        run("DECLARE x int; BEGIN EXECUTE 'SELECT 1 + 2' INTO x; RETURN x; END"),
        Datum::Int4(3)
    );
}

#[test]
fn dynamic_execute_using() {
    assert_eq!(
        run("DECLARE x int; BEGIN EXECUTE 'SELECT $1 + $2' INTO x USING 3, 4; RETURN x; END"),
        Datum::Int4(7)
    );
}

#[test]
fn return_next_and_return_query_collect_rows() {
    let mut spi = items_spi();
    let mut function = compile(
        "BEGIN
             RETURN NEXT 1;
             RETURN NEXT 2;
             RETURN QUERY SELECT id FROM items ORDER BY id;
             RETURN 0;
         END",
        OID_INT4,
    );
    let result = function.call(&[], &mut spi).unwrap();
    assert_eq!(
        result.rows,
        vec![
            vec![Datum::Int4(1)],
            vec![Datum::Int4(2)],
            vec![Datum::Int4(1)],
            vec![Datum::Int4(2)],
        ]
    );
}

// -- exceptions ------------------------------------------------------------

#[test]
fn exception_handler_catches_others() {
    let value = run("BEGIN
             BEGIN
                 RAISE EXCEPTION 'boom';
             EXCEPTION WHEN OTHERS THEN
                 RETURN 1;
             END;
         END");
    assert_eq!(value, Datum::Int4(1));
}

#[test]
fn division_by_zero_condition() {
    let value = run("DECLARE x int;
         BEGIN
             x := 1 / 0;
             RETURN x;
         EXCEPTION WHEN division_by_zero THEN
             RETURN 42;
         END");
    assert_eq!(value, Datum::Int4(42));
}

#[test]
fn sqlstate_code_condition() {
    let value = run("BEGIN
             BEGIN
                 RAISE EXCEPTION 'x' USING ERRCODE = '22012';
             EXCEPTION WHEN SQLSTATE '22012' THEN
                 RETURN 7;
             END;
         END");
    assert_eq!(value, Datum::Int4(7));
}

#[test]
fn condition_list_with_or() {
    let value = run("BEGIN
             BEGIN
                 RAISE EXCEPTION 'x' USING ERRCODE = '22012';
             EXCEPTION WHEN unique_violation OR division_by_zero THEN
                 RETURN 5;
             END;
         END");
    assert_eq!(value, Datum::Int4(5));
}

#[test]
fn sqlerrm_and_sqlstate_are_available() {
    assert_eq!(
        run_text(
            "BEGIN
                 BEGIN
                     RAISE EXCEPTION 'boom %', 1;
                 EXCEPTION WHEN OTHERS THEN
                     RETURN SQLSTATE || ':' || SQLERRM;
                 END;
             END"
        ),
        Datum::Text("P0001:boom 1".into())
    );
}

#[test]
fn re_raise_reaches_outer_handler() {
    let value = run("BEGIN
             BEGIN
                 RAISE EXCEPTION 'inner';
             EXCEPTION WHEN OTHERS THEN
                 RAISE;
             END;
         EXCEPTION WHEN OTHERS THEN
             RETURN 9;
         END");
    assert_eq!(value, Datum::Int4(9));
}

#[test]
fn exception_rolls_back_block_variables() {
    let value = run("DECLARE x int := 1;
         BEGIN
             x := 2;
             RAISE EXCEPTION 'boom';
         EXCEPTION WHEN OTHERS THEN
             RETURN x;
         END");
    assert_eq!(value, Datum::Int4(1));
}

#[test]
fn exception_rolls_back_sql_effects() {
    let mut spi = MemorySpi::new();
    spi.create_table("t", &[("v", OID_INT4)]);
    let mut function = compile(
        "BEGIN
             BEGIN
                 INSERT INTO t VALUES (1);
                 RAISE EXCEPTION 'boom';
             EXCEPTION WHEN OTHERS THEN
                 NULL;
             END;
             RETURN 0;
         END",
        OID_INT4,
    );
    function.call(&[], &mut spi).unwrap();
    assert!(spi.rows("t").unwrap().is_empty());
}

// -- RAISE -----------------------------------------------------------------

#[test]
fn raise_notice_formats_arguments() {
    let mut function = compile(
        "BEGIN
             RAISE NOTICE 'hello % and %%', 'world';
             RETURN 1;
         END",
        OID_INT4,
    );
    let mut spi = MemorySpi::new();
    let result = function.call(&[], &mut spi).unwrap();
    assert_eq!(result.notices.len(), 1);
    assert_eq!(result.notices[0].message, "hello world and %");
    assert_eq!(result.notices[0].level.as_str(), "NOTICE");
}

#[test]
fn raise_with_too_few_arguments_fails() {
    let error = run_error("BEGIN RAISE EXCEPTION 'x % %', 1; END");
    assert_eq!(error.sqlstate, "42601");
}

#[test]
fn raise_using_message_and_detail() {
    let error = run_error(
        "BEGIN
             RAISE EXCEPTION USING ERRCODE = '22012', MESSAGE = 'custom', DETAIL = 'why';
         END",
    );
    assert_eq!(error.sqlstate, "22012");
    assert_eq!(error.message, "custom");
    assert_eq!(error.detail.as_deref(), Some("why"));
}

// -- cursors ---------------------------------------------------------------

#[test]
fn cursor_fetch_loop() {
    let mut spi = items_spi();
    let value = run_with_spi(
        "DECLARE total int := 0; v int;
         BEGIN
             OPEN c FOR SELECT id FROM items ORDER BY id;
             LOOP
                 FETCH c INTO v;
                 EXIT WHEN NOT FOUND;
                 total := total + v;
             END LOOP;
             CLOSE c;
             RETURN total;
         END",
        &mut spi,
    );
    assert_eq!(value, Datum::Int4(3));
}

#[test]
fn refcursor_variable_names_the_cursor() {
    let mut spi = items_spi();
    let value = run_with_spi(
        "DECLARE c refcursor := 'cur'; v int;
         BEGIN
             OPEN c FOR SELECT id FROM items WHERE id = 1;
             FETCH c INTO v;
             CLOSE c;
             RETURN v;
         END",
        &mut spi,
    );
    assert_eq!(value, Datum::Int4(1));
}

#[test]
fn closing_an_unknown_cursor_raises() {
    let error = run_error("BEGIN CLOSE nope; RETURN 0; END");
    assert_eq!(error.sqlstate, "34000");
}

// -- errors and limits -----------------------------------------------------

#[test]
fn syntax_error_reports_position() {
    let source = "BEGIN\n  x := ;\nEND";
    let error = PlpgsqlFunction::compile(source, &[], OID_INT4).unwrap_err();
    assert_eq!(error.sqlstate, "42601");
    assert_eq!(error.position, Some(source.find(';').unwrap()));
}

#[test]
fn commit_is_rejected() {
    let error = run_error("BEGIN COMMIT; END");
    assert_eq!(error.sqlstate, "2D000");
}

#[test]
fn statement_timeout_hook() {
    let mut function = compile("BEGIN LOOP NULL; END LOOP; END", OID_INT4)
        .with_statement_timeout(Some(Duration::ZERO));
    let mut spi = MemorySpi::new();
    let error = function.call(&[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "57014");
}

/// SPI wrapper that re-enters the same PL/pgSQL function when the SQL text is
/// `recurse`.
struct RecursiveSpi {
    function: Option<PlpgsqlFunction>,
    inner: MemorySpi,
}

impl Spi for RecursiveSpi {
    fn prepare(&mut self, sql: &str, param_types: &[u32]) -> Result<SpiPlan, SpiError> {
        self.inner.prepare(sql, param_types)
    }

    fn execute(&mut self, plan: &SpiPlan, params: &[Datum]) -> Result<SpiResult, SpiError> {
        if plan.sql.trim() == "recurse" {
            let mut function = self.function.take().expect("function present");
            self.function = Some(function.clone());
            let outcome = function.call(&[], self);
            match outcome {
                Ok(_) => Ok(SpiResult::new(Vec::new(), "SELECT 0")),
                Err(error) => Err(SpiError::new(error.sqlstate, error.message)),
            }
        } else {
            self.inner.execute(plan, params)
        }
    }
}

#[test]
fn recursion_depth_limit() {
    let base = compile("BEGIN EXECUTE 'recurse'; RETURN 1; END", OID_INT4).with_max_depth(3);
    let mut spi = RecursiveSpi {
        function: Some(base.clone()),
        inner: MemorySpi::new(),
    };
    let mut top = base;
    let error = top.call(&[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "54001");
}

#[test]
fn quoted_and_keyword_type_names() {
    assert_eq!(
        run("DECLARE x bigint := 2; y numeric(10, 2) := 1.5; BEGIN RETURN x::int + y::int; END"),
        Datum::Int4(4)
    );
}

#[test]
fn parameter_names_resolve_in_expressions() {
    let mut function = PlpgsqlFunction::compile_with_params(
        "BEGIN RETURN p * 2; END",
        &[ParamDef::new("p", OID_INT4)],
        OID_INT4,
    )
    .unwrap();
    let mut spi = MemorySpi::new();
    assert_eq!(
        function.call(&[Datum::Int4(21)], &mut spi).unwrap().value,
        Datum::Int4(42)
    );
}

#[test]
fn return_value_is_coerced_to_the_return_type() {
    let mut function = PlpgsqlFunction::compile("BEGIN RETURN 42; END", &[], OID_TEXT).unwrap();
    let mut spi = MemorySpi::new();
    assert_eq!(
        function.call(&[], &mut spi).unwrap().value,
        Datum::Text("42".into())
    );
}

#[test]
fn return_query_execute_runs_dynamic_sql() {
    let mut spi = items_spi();
    let mut function = compile(
        "BEGIN
             RETURN QUERY EXECUTE 'SELECT id FROM items ORDER BY id';
             RETURN 0;
         END",
        OID_INT4,
    );
    let result = function.call(&[], &mut spi).unwrap();
    assert_eq!(
        result.rows,
        vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]
    );
}

#[test]
fn exit_block_label_leaves_the_block() {
    assert_eq!(
        run("BEGIN
                 <<blk>>
                 BEGIN
                     EXIT blk;
                     RETURN 0;
                 END;
                 RETURN 1;
             END"),
        Datum::Int4(1)
    );
}

#[test]
fn fetch_absolute_position() {
    let mut spi = items_spi();
    let value = run_with_spi(
        "DECLARE v int;
         BEGIN
             OPEN c FOR SELECT id FROM items ORDER BY id;
             FETCH ABSOLUTE 2 FROM c INTO v;
             CLOSE c;
             RETURN v;
         END",
        &mut spi,
    );
    assert_eq!(value, Datum::Int4(2));
}

#[test]
fn raise_warning_is_a_notice() {
    let mut function = compile(
        "BEGIN
             RAISE WARNING 'careful';
             RETURN 1;
         END",
        OID_INT4,
    );
    let mut spi = MemorySpi::new();
    let result = function.call(&[], &mut spi).unwrap();
    assert_eq!(result.notices[0].level.as_str(), "WARNING");
    assert_eq!(result.notices[0].message, "careful");
}

#[test]
fn get_diagnostics_after_insert() {
    let mut spi = MemorySpi::new();
    spi.create_table("log", &[("value", OID_INT4)]);
    let value = run_with_spi(
        "DECLARE n int;
         BEGIN
             INSERT INTO log VALUES (1);
             GET DIAGNOSTICS n = ROW_COUNT;
             RETURN n;
         END",
        &mut spi,
    );
    assert_eq!(value, Datum::Int4(1));
}

#[test]
fn exception_detail_is_exposed() {
    assert_eq!(
        run_text(
            "BEGIN
                 BEGIN
                     RAISE EXCEPTION USING DETAIL = 'the detail';
                 EXCEPTION WHEN OTHERS THEN
                     RETURN PG_EXCEPTION_DETAIL;
                 END;
             END"
        ),
        Datum::Text("the detail".into())
    );
}

#[test]
fn alias_for_variable() {
    assert_eq!(
        run("DECLARE
                 x int := 5;
                 a ALIAS FOR x;
             BEGIN
                 RETURN a;
             END"),
        Datum::Int4(5)
    );
}

#[test]
fn row_field_assignment() {
    let mut spi = items_spi();
    let value = run_with_spi(
        "DECLARE r items%ROWTYPE;
         BEGIN
             r.id := 5;
             RETURN r.id;
         END",
        &mut spi,
    );
    assert_eq!(value, Datum::Int4(5));
}

#[test]
fn runtime_errors_carry_context() {
    let error = run_error("BEGIN BEGIN RAISE EXCEPTION 'x'; END; END");
    assert!(!error.context.is_empty());
}
