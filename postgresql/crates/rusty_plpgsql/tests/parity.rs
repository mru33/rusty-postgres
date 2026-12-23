//! Parity tests for behavior checked against PostgreSQL 18.

use rusty_plpgsql::{MemorySpi, PlpgsqlError, PlpgsqlFunction};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_INT4, OID_TEXT};

fn items_spi() -> MemorySpi {
    let mut spi = MemorySpi::new();
    spi.create_table("t", &[("id", OID_INT4), ("name", OID_TEXT)]);
    spi.insert_row("t", vec![Datum::Int4(1), Datum::Text("a".into())])
        .unwrap();
    spi.insert_row("t", vec![Datum::Int4(2), Datum::Text("b".into())])
        .unwrap();
    spi
}

fn compile(source: &str) -> PlpgsqlFunction {
    PlpgsqlFunction::compile(source, &[], OID_INT4).expect("function compiles")
}

fn run(source: &str) -> Datum {
    let mut function = compile(source);
    let mut spi = items_spi();
    function.call(&[], &mut spi).expect("function runs").value
}

fn run_error(source: &str) -> PlpgsqlError {
    let mut function = match PlpgsqlFunction::compile(source, &[], OID_INT4) {
        Ok(function) => function,
        Err(error) => return error,
    };
    let mut spi = items_spi();
    function.call(&[], &mut spi).expect_err("function fails")
}

// -- declarations ----------------------------------------------------------

#[test]
fn assignment_to_constant_is_rejected_at_compile_time() {
    let error = run_error("DECLARE c CONSTANT int := 1; BEGIN c := 2; RETURN c; END");
    assert_eq!(error.sqlstate, "22005");
    assert_eq!(error.message, "variable \"c\" is declared CONSTANT");
}

#[test]
fn assignment_to_constant_in_a_dead_branch_is_rejected() {
    let error =
        run_error("DECLARE c CONSTANT int := 1; BEGIN IF false THEN c := 2; END IF; RETURN c; END");
    assert_eq!(error.sqlstate, "22005");
}

#[test]
fn not_null_assignment_matches_postgresql() {
    let error = run_error("DECLARE v int NOT NULL := 1; BEGIN v := NULL; RETURN v; END");
    assert_eq!(error.sqlstate, "22004");
    assert_eq!(
        error.message,
        "null value cannot be assigned to variable \"v\" declared NOT NULL"
    );
}

#[test]
fn percent_type_and_rowtype_resolve_against_the_relation() {
    assert_eq!(
        run("DECLARE x t.id%TYPE; BEGIN x := 5; RETURN x + 1; END"),
        Datum::Int4(6)
    );
    assert_eq!(
        run("DECLARE r t%ROWTYPE; BEGIN r.id := 3; RETURN r.id; END"),
        Datum::Int4(3)
    );
}

#[test]
fn wildcard_into_record_keeps_column_names() {
    assert_eq!(
        run("DECLARE r record; BEGIN SELECT * INTO r FROM t WHERE id = 2; RETURN r.id; END"),
        Datum::Int4(2)
    );
}

// -- cursors ---------------------------------------------------------------

#[test]
fn fetch_requires_an_into_clause() {
    let error = run_error("DECLARE c refcursor; BEGIN OPEN c FOR SELECT 1; FETCH c; END");
    assert_eq!(error.sqlstate, "42601");
}

#[test]
fn move_advances_and_updates_found() {
    assert_eq!(
        run(
            "DECLARE c refcursor; BEGIN OPEN c FOR SELECT id FROM t; MOVE c; IF FOUND THEN RETURN 1; END IF; RETURN 0; END"
        ),
        Datum::Int4(1)
    );
    assert_eq!(
        run(
            "DECLARE c refcursor; BEGIN OPEN c FOR SELECT id FROM t; MOVE c; MOVE c; MOVE c; IF FOUND THEN RETURN 1; END IF; RETURN 0; END"
        ),
        Datum::Int4(0)
    );
}

#[test]
fn move_reports_row_count() {
    assert_eq!(
        run(
            "DECLARE c refcursor; n int; BEGIN OPEN c FOR SELECT id FROM t; MOVE FORWARD ALL FROM c; GET DIAGNOSTICS n = ROW_COUNT; RETURN n; END"
        ),
        Datum::Int4(2)
    );
    assert_eq!(
        run(
            "DECLARE c refcursor; n int; BEGIN OPEN c FOR SELECT id FROM t; MOVE ABSOLUTE 0 FROM c; GET DIAGNOSTICS n = ROW_COUNT; RETURN n; END"
        ),
        Datum::Int4(0)
    );
}

#[test]
fn move_backward_requires_a_scrollable_cursor() {
    let error = run_error(
        "DECLARE c refcursor; BEGIN OPEN c FOR SELECT id FROM t; MOVE ALL FROM c; MOVE PRIOR FROM c; RETURN 1; END",
    );
    assert_eq!(error.sqlstate, "55000");
    assert_eq!(error.message, "cursor can only scan forward");
    assert_eq!(
        run(
            "DECLARE c refcursor; n int; BEGIN OPEN c SCROLL FOR SELECT id FROM t; MOVE ALL FROM c; MOVE PRIOR FROM c; GET DIAGNOSTICS n = ROW_COUNT; RETURN n; END"
        ),
        Datum::Int4(1)
    );
}

#[test]
fn fetch_into_may_not_return_multiple_rows() {
    let error = run_error(
        "DECLARE c refcursor; x int; BEGIN OPEN c FOR SELECT id FROM t; FETCH FORWARD 2 FROM c INTO x; RETURN x; END",
    );
    assert_eq!(error.sqlstate, "0A000");
    assert_eq!(error.message, "FETCH statement cannot return multiple rows");
}

#[test]
fn unopened_refcursor_is_null() {
    let error = run_error("DECLARE c refcursor; BEGIN MOVE c; RETURN 1; END");
    assert_eq!(error.sqlstate, "22004");
    assert_eq!(error.message, "cursor variable \"c\" is null");
}

// -- dynamic SQL -----------------------------------------------------------

#[test]
fn execute_into_strict_checks_the_row_count() {
    let error = run_error(
        "DECLARE x int; BEGIN EXECUTE 'SELECT id FROM t WHERE id = 9' INTO STRICT x; RETURN x; END",
    );
    assert_eq!(error.sqlstate, "P0002");
    assert_eq!(error.message, "query returned no rows");
    let error =
        run_error("DECLARE x int; BEGIN EXECUTE 'SELECT id FROM t' INTO STRICT x; RETURN x; END");
    assert_eq!(error.sqlstate, "P0003");
    assert_eq!(error.message, "query returned more than one row");
}

// -- RAISE and diagnostics --------------------------------------------------

#[test]
fn raise_sqlstate_uses_the_code_as_message() {
    let error = run_error("BEGIN RAISE SQLSTATE '22012'; END");
    assert_eq!(error.sqlstate, "22012");
    assert_eq!(error.message, "22012");
}

#[test]
fn bare_raise_outside_handler_matches_postgresql() {
    let error = run_error("BEGIN RAISE; END");
    assert_eq!(error.sqlstate, "0Z002");
    assert_eq!(
        error.message,
        "RAISE without parameters cannot be used outside an exception handler"
    );
}

#[test]
fn raise_using_fields_reach_stacked_diagnostics() {
    assert_eq!(
        run(
            "DECLARE d text; h text; BEGIN BEGIN RAISE EXCEPTION 'x' USING DETAIL = 'dd', HINT = 'hh'; EXCEPTION WHEN OTHERS THEN GET STACKED DIAGNOSTICS d = PG_EXCEPTION_DETAIL, h = PG_EXCEPTION_HINT; RETURN length(d) + length(h); END; END"
        ),
        Datum::Int4(4)
    );
}

#[test]
fn current_diagnostics_reject_stacked_only_items() {
    let error = run_error("DECLARE m text; BEGIN GET DIAGNOSTICS m = MESSAGE_TEXT; RETURN 1; END");
    assert_eq!(error.sqlstate, "42601");
    assert_eq!(
        error.message,
        "diagnostics item MESSAGE_TEXT is not allowed in GET CURRENT DIAGNOSTICS"
    );
}

// -- control flow and special variables ------------------------------------

#[test]
fn exit_with_unknown_label_matches_postgresql() {
    let error = run_error("BEGIN EXIT nope; RETURN 1; END");
    assert_eq!(error.sqlstate, "42601");
    assert_eq!(
        error.message,
        "there is no label \"nope\" attached to any block or loop enclosing this statement"
    );
    let error = run_error("BEGIN EXIT; RETURN 1; END");
    assert_eq!(
        error.message,
        "EXIT cannot be used outside a loop, unless it has a label"
    );
}

#[test]
fn found_is_assignable() {
    assert_eq!(
        run("BEGIN FOUND := false; IF FOUND THEN RETURN 1; END IF; RETURN 0; END"),
        Datum::Int4(0)
    );
}

#[test]
fn sqlstate_is_constant_inside_a_handler() {
    let error = run_error(
        "BEGIN BEGIN RAISE EXCEPTION 'x'; EXCEPTION WHEN OTHERS THEN SQLSTATE := '00000'; RETURN 1; END; END",
    );
    assert_eq!(error.sqlstate, "22005");
    assert_eq!(error.message, "variable \"sqlstate\" is declared CONSTANT");
}
