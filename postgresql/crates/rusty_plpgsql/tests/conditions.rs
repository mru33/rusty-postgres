//! Tests for exception conditions, stacked diagnostics, block labels, record
//! variables and diagnostics items.

use rusty_plpgsql::{MemorySpi, PlpgsqlError, PlpgsqlFunction, condition_sqlstate};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT4, OID_TEXT};

fn compile(source: &str, return_type: u32) -> PlpgsqlFunction {
    PlpgsqlFunction::compile(source, &[], return_type).expect("function compiles")
}

fn run(source: &str) -> Datum {
    let mut function = compile(source, OID_INT4);
    let mut spi = MemorySpi::new();
    function.call(&[], &mut spi).expect("function runs").value
}

fn run_bool(source: &str) -> Datum {
    let mut function = compile(source, OID_BOOL);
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
    spi.insert_row("items", vec![Datum::Int4(1), Datum::Text("a".into())])
        .unwrap();
    spi.insert_row("items", vec![Datum::Int4(2), Datum::Text("b".into())])
        .unwrap();
    spi
}

// -- condition matching ----------------------------------------------------

#[test]
fn condition_by_class_name() {
    let value = run("BEGIN
             BEGIN
                 PERFORM 1 / 0;
             EXCEPTION WHEN data_exception THEN
                 RETURN 1;
             END;
         END");
    assert_eq!(value, Datum::Int4(1));
}

#[test]
fn condition_by_sqlstate_class_prefix() {
    let value = run("BEGIN
             BEGIN
                 PERFORM 1 / 0;
             EXCEPTION WHEN SQLSTATE '22' THEN
                 RETURN 2;
             END;
         END");
    assert_eq!(value, Datum::Int4(2));
}

#[test]
fn condition_or_list_matches_second_name() {
    let value = run("BEGIN
             BEGIN
                 PERFORM 1 / 0;
             EXCEPTION WHEN unique_violation OR division_by_zero THEN
                 RETURN 3;
             END;
         END");
    assert_eq!(value, Datum::Int4(3));
}

#[test]
fn condition_table_covers_integrity_names() {
    assert_eq!(condition_sqlstate("unique_violation"), Some("23505"));
    assert_eq!(condition_sqlstate("foreign_key_violation"), Some("23503"));
    assert_eq!(condition_sqlstate("check_violation"), Some("23514"));
    assert_eq!(condition_sqlstate("not_null_violation"), Some("23502"));
    assert_eq!(condition_sqlstate("division_by_zero"), Some("22012"));
    assert_eq!(condition_sqlstate("undefined_table"), Some("42P01"));
    assert_eq!(condition_sqlstate("undefined_column"), Some("42703"));
    assert_eq!(condition_sqlstate("query_canceled"), Some("57014"));
    assert_eq!(condition_sqlstate("too_many_rows"), Some("P0003"));
    assert_eq!(condition_sqlstate("no_data_found"), Some("P0002"));
}

#[test]
fn class_names_are_prefix_codes() {
    assert_eq!(condition_sqlstate("data_exception"), Some("22"));
    assert_eq!(
        condition_sqlstate("integrity_constraint_violation"),
        Some("23")
    );
    let error = PlpgsqlError::new("23505", "duplicate key");
    assert!(error.matches_sqlstate("23"));
    assert!(error.matches_sqlstate("23505"));
    assert!(!error.matches_sqlstate("22012"));
}

// -- stacked diagnostics ---------------------------------------------------

#[test]
fn stacked_diagnostics_exposes_all_fields() {
    let value = run_text(
        "DECLARE s text; m text; d text; h text; c text; k text; dt text; t text; sc text;
         BEGIN
             BEGIN
                 RAISE EXCEPTION 'boom'
                     USING DETAIL = 'detail', HINT = 'hint',
                           COLUMN = 'col', CONSTRAINT = 'con', DATATYPE = 'typ',
                           TABLE = 'tab', SCHEMA = 'sch';
             EXCEPTION WHEN OTHERS THEN
                 GET STACKED DIAGNOSTICS
                     s = RETURNED_SQLSTATE,
                     m = MESSAGE_TEXT,
                     d = PG_EXCEPTION_DETAIL,
                     h = PG_EXCEPTION_HINT,
                     c = COLUMN_NAME,
                     k = CONSTRAINT_NAME,
                     dt = PG_DATATYPE_NAME,
                     t = TABLE_NAME,
                     sc = SCHEMA_NAME;
                 RETURN s || ':' || m || ':' || d || ':' || h || ':' || c || ':' || k || ':' || dt || ':' || t || ':' || sc;
             END;
         END",
    );
    assert_eq!(
        value,
        Datum::Text("P0001:boom:detail:hint:col:con:typ:tab:sch".into())
    );
}

#[test]
fn stacked_exception_context_is_available() {
    assert_eq!(
        run_bool(
            "DECLARE ctx text;
             BEGIN
                 BEGIN
                     RAISE EXCEPTION 'boom';
                 EXCEPTION WHEN OTHERS THEN
                     GET STACKED DIAGNOSTICS ctx = PG_EXCEPTION_CONTEXT;
                     RETURN length(ctx) > 0;
                 END;
             END"
        ),
        Datum::Bool(true)
    );
}

// -- re-raise --------------------------------------------------------------

#[test]
fn re_raise_preserves_error_and_adds_context() {
    let error = run_error(
        "BEGIN
             BEGIN
                 RAISE EXCEPTION 'boom' USING DETAIL = 'kept';
             EXCEPTION WHEN OTHERS THEN
                 RAISE;
             END;
         END",
    );
    assert_eq!(error.sqlstate, "P0001");
    assert_eq!(error.message, "boom");
    assert_eq!(error.detail.as_deref(), Some("kept"));
    assert!(
        error
            .context
            .iter()
            .any(|entry| entry.contains("exception handler")),
        "context was {:?}",
        error.context
    );
}

// -- labeled blocks --------------------------------------------------------

#[test]
fn labeled_block_qualifies_shadowed_variables() {
    let value = run("<<blk>>
         DECLARE x int := 1;
         BEGIN
             DECLARE x int := 2;
             BEGIN
                 RETURN blk.x + x;
             END;
         END blk;");
    assert_eq!(value, Datum::Int4(3));
}

#[test]
fn labeled_exit_leaves_the_block() {
    let value = run("DECLARE i int := 0;
         BEGIN
             <<blk>>
             BEGIN
                 LOOP
                     i := i + 1;
                     EXIT blk WHEN i = 3;
                 END LOOP;
             END blk;
             RETURN i;
         END");
    assert_eq!(value, Datum::Int4(3));
}

#[test]
fn labeled_continue_skips_iterations() {
    let value = run("DECLARE total int := 0;
         BEGIN
             <<lbl>>
             FOR i IN 1..5 LOOP
                 CONTINUE lbl WHEN i % 2 = 0;
                 total := total + i;
             END LOOP lbl;
             RETURN total;
         END");
    assert_eq!(value, Datum::Int4(9));
}

// -- record dynamics -------------------------------------------------------

#[test]
fn record_fields_must_exist_before_assignment() {
    let error = run_error(
        "DECLARE r record;
         BEGIN
             r.name := 'a';
             RETURN 1;
         END",
    );
    assert_eq!(error.sqlstate, "42703");
    assert_eq!(error.message, "record \"r\" has no field \"name\"");
}

#[test]
fn record_expands_array_rows() {
    let value = run("DECLARE r record;
         BEGIN
             r := ROW(1, 2);
             RETURN r.f2;
         END");
    assert_eq!(value, Datum::Int4(2));
}

#[test]
fn return_next_emits_a_composite_row() {
    let mut spi = items_spi();
    let mut function = compile(
        "DECLARE r record;
         BEGIN
             SELECT id, name INTO r FROM items WHERE id = 1;
             RETURN NEXT r;
             RETURN 1;
         END",
        OID_INT4,
    );
    let result = function.call(&[], &mut spi).unwrap();
    assert_eq!(
        result.rows,
        vec![vec![Datum::Int4(1), Datum::Text("a".into())]]
    );
}

#[test]
fn return_query_emits_composite_rows() {
    let mut spi = items_spi();
    let mut function = compile(
        "BEGIN
             RETURN QUERY SELECT id, name FROM items ORDER BY id;
             RETURN 0;
         END",
        OID_INT4,
    );
    let result = function.call(&[], &mut spi).unwrap();
    assert_eq!(
        result.rows,
        vec![
            vec![Datum::Int4(1), Datum::Text("a".into())],
            vec![Datum::Int4(2), Datum::Text("b".into())],
        ]
    );
}

// -- strict SELECT INTO ----------------------------------------------------

#[test]
fn select_into_strict_without_rows_is_no_data_found() {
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
fn select_into_strict_with_many_rows_uses_too_many_rows() {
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
fn scalar_subquery_many_rows_is_cardinality_violation() {
    let mut spi = items_spi();
    let mut function = compile("BEGIN RETURN (SELECT id FROM items); END", OID_INT4);
    let error = function.call(&[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "21000");
}

// -- diagnostics items -----------------------------------------------------

#[test]
fn diagnostics_pg_context_and_exception_context() {
    assert_eq!(
        run_bool(
            "DECLARE ctx text; ectx text;
             BEGIN
                 BEGIN
                     RAISE EXCEPTION 'boom';
                 EXCEPTION WHEN OTHERS THEN
                     GET DIAGNOSTICS ctx = PG_CONTEXT;
                     GET STACKED DIAGNOSTICS ectx = PG_EXCEPTION_CONTEXT;
                     RETURN length(ctx) > 0 AND length(ectx) > 0;
                 END;
             END"
        ),
        Datum::Bool(true)
    );
}

#[test]
fn diagnostics_pg_routine_oid_and_pg_node_oid() {
    let mut function = compile(
        "DECLARE routine oid; node oid;
         BEGIN
             GET DIAGNOSTICS routine = PG_ROUTINE_OID, node = PG_NODE_OID;
             RETURN routine IS NOT NULL AND node IS NULL;
         END",
        OID_BOOL,
    )
    .with_routine_oid(1234);
    let mut spi = MemorySpi::new();
    assert_eq!(
        function.call(&[], &mut spi).unwrap().value,
        Datum::Bool(true)
    );
}
