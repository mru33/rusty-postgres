//! End-to-end tests for the SPI bridge over real heap relations.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_catalog::Oid;
use rusty_plpgsql::Spi;
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_INT4, OID_TEXT};

use crate::{FunctionCaller, SpiBridgeError, SpiSession};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A temporary directory removed when the guard drops.
struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(name: &str) -> Self {
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rusty_spi_{name}_{}_{}",
            std::process::id(),
            counter
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn session(name: &str) -> (TestDir, SpiSession) {
    let dir = TestDir::new(name);
    let session = SpiSession::new(dir.path()).expect("open session");
    (dir, session)
}

fn create_table(session: &mut SpiSession) -> Oid {
    session
        .create_table("t", &[("id", OID_INT4), ("name", OID_TEXT)])
        .expect("create table")
}

fn ints(session: &mut SpiSession, sql: &str) -> Vec<i32> {
    session
        .run(sql, &[])
        .expect("query")
        .rows
        .into_iter()
        .map(|row| match row.into_iter().next() {
            Some(Datum::Int4(value)) => value,
            other => panic!("expected int4, got {other:?}"),
        })
        .collect()
}

fn text_rows(session: &mut SpiSession, sql: &str) -> Vec<Vec<Datum>> {
    session.run(sql, &[]).expect("query").rows
}

#[test]
fn prepare_and_execute_select_with_parameters() {
    let (_dir, mut session) = session("prepare_select");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b')", &[])
        .unwrap();

    let plan = session
        .prepare("SELECT id FROM t WHERE id = $1", &[OID_INT4])
        .unwrap();
    let result = session.execute(&plan, &[Datum::Int4(2)]).unwrap();
    assert_eq!(result.rows, vec![vec![Datum::Int4(2)]]);
    assert_eq!(result.command_tag, "SELECT 1");
}

#[test]
fn select_without_parameters() {
    let (_dir, mut session) = session("select_plain");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b')", &[])
        .unwrap();
    assert_eq!(
        ints(&mut session, "SELECT id FROM t ORDER BY id"),
        vec![1, 2]
    );
}

#[test]
fn insert_reports_row_count() {
    let (_dir, mut session) = session("insert_count");
    create_table(&mut session);
    let result = session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b')", &[])
        .unwrap();
    assert_eq!(result.command_tag, "INSERT 0 2");
    assert_eq!(result.row_count(), 2);
    assert_eq!(session.row_count(), 2);
    assert_eq!(session.command_tag(), "INSERT 0 2");
}

#[test]
fn update_reports_row_count() {
    let (_dir, mut session) = session("update_count");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')", &[])
        .unwrap();
    let result = session
        .run("UPDATE t SET name = 'x' WHERE id >= 2", &[])
        .unwrap();
    assert_eq!(result.command_tag, "UPDATE 2");
    assert_eq!(result.row_count(), 2);
}

#[test]
fn delete_reports_row_count() {
    let (_dir, mut session) = session("delete_count");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')", &[])
        .unwrap();
    let result = session.run("DELETE FROM t WHERE id = 2", &[]).unwrap();
    assert_eq!(result.command_tag, "DELETE 1");
    assert_eq!(result.row_count(), 1);
    assert_eq!(
        ints(&mut session, "SELECT id FROM t ORDER BY id"),
        vec![1, 3]
    );
}

#[test]
fn insert_returning_returns_rows() {
    let (_dir, mut session) = session("insert_returning");
    create_table(&mut session);
    let result = session
        .run("INSERT INTO t VALUES (7, 'g') RETURNING id, name", &[])
        .unwrap();
    assert_eq!(result.command_tag, "INSERT 0 1");
    assert_eq!(
        result.rows,
        vec![vec![Datum::Int4(7), Datum::Text("g".into())]]
    );
}

#[test]
fn null_parameters_are_bound() {
    let (_dir, mut session) = session("null_params");
    create_table(&mut session);
    let result = session
        .run(
            "INSERT INTO t VALUES ($1, $2) RETURNING id, name",
            &[Datum::Null, Datum::Null],
        )
        .unwrap();
    assert_eq!(result.rows, vec![vec![Datum::Null, Datum::Null]]);
    let rows = text_rows(&mut session, "SELECT id, name FROM t");
    assert_eq!(rows, vec![vec![Datum::Null, Datum::Null]]);
}

#[test]
fn text_parameter_is_cast_to_declared_type() {
    let (_dir, mut session) = session("cast_param");
    create_table(&mut session);
    session.run("INSERT INTO t VALUES (1, 'a')", &[]).unwrap();
    let plan = session
        .prepare("SELECT id FROM t WHERE id = $1", &[OID_INT4])
        .unwrap();
    let result = session.execute(&plan, &[Datum::Text("1".into())]).unwrap();
    assert_eq!(result.rows, vec![vec![Datum::Int4(1)]]);
}

#[test]
fn type_mismatch_is_datatype_mismatch() {
    let (_dir, mut session) = session("type_mismatch");
    create_table(&mut session);
    let plan = session
        .prepare("SELECT id FROM t WHERE id = $1", &[OID_INT4])
        .unwrap();
    let error = session
        .execute(&plan, &[Datum::Text("not a number".into())])
        .unwrap_err();
    let error: SpiBridgeError = error.into();
    assert_eq!(error.sqlstate(), "42804");
    assert!(error.message().contains("parameter $1"));
}

#[test]
fn arity_mismatch_is_undefined_parameter() {
    let (_dir, mut session) = session("arity");
    create_table(&mut session);
    let plan = session
        .prepare("SELECT id FROM t WHERE id = $1", &[OID_INT4])
        .unwrap();
    let error = session.execute(&plan, &[]).unwrap_err();
    let error: SpiBridgeError = error.into();
    assert_eq!(error.sqlstate(), "42P02");
}

#[test]
fn missing_parameter_is_undefined_parameter() {
    let (_dir, mut session) = session("missing_param");
    create_table(&mut session);
    let error = session
        .run("SELECT id FROM t WHERE id = $2", &[Datum::Int4(1)])
        .unwrap_err();
    assert_eq!(error.sqlstate(), "42P02");
}

#[test]
fn savepoint_rollback_restores_rows() {
    let (_dir, mut session) = session("savepoint_rollback");
    create_table(&mut session);
    session.run("INSERT INTO t VALUES (1, 'a')", &[]).unwrap();

    let savepoint = session.savepoint();
    session.run("INSERT INTO t VALUES (2, 'b')", &[]).unwrap();
    assert_eq!(
        ints(&mut session, "SELECT id FROM t ORDER BY id"),
        vec![1, 2]
    );

    session.rollback_to(savepoint);
    assert_eq!(ints(&mut session, "SELECT id FROM t ORDER BY id"), vec![1]);
    session.release(savepoint);

    session.run("INSERT INTO t VALUES (3, 'c')", &[]).unwrap();
    assert_eq!(
        ints(&mut session, "SELECT id FROM t ORDER BY id"),
        vec![1, 3]
    );
}

#[test]
fn savepoint_release_keeps_rows() {
    let (_dir, mut session) = session("savepoint_release");
    create_table(&mut session);
    let savepoint = session.savepoint();
    session.run("INSERT INTO t VALUES (1, 'a')", &[]).unwrap();
    session.release(savepoint);
    assert_eq!(ints(&mut session, "SELECT id FROM t ORDER BY id"), vec![1]);
    assert_eq!(session.savepoint_depth(), 0);
}

#[test]
fn nested_savepoints_roll_back_only_the_inner_one() {
    let (_dir, mut session) = session("nested_savepoints");
    create_table(&mut session);
    session.run("INSERT INTO t VALUES (1, 'a')", &[]).unwrap();

    let outer = session.savepoint();
    session.run("INSERT INTO t VALUES (2, 'b')", &[]).unwrap();
    let inner = session.savepoint();
    session.run("INSERT INTO t VALUES (3, 'c')", &[]).unwrap();
    session.rollback_to(inner);
    session.release(inner);

    assert_eq!(
        ints(&mut session, "SELECT id FROM t ORDER BY id"),
        vec![1, 2]
    );
    session.rollback_to(outer);
    session.release(outer);
    assert_eq!(ints(&mut session, "SELECT id FROM t ORDER BY id"), vec![1]);
}

#[test]
fn exception_block_rolls_back_its_sql_effects() {
    let (_dir, mut session) = session("exception_block");
    create_table(&mut session);
    let source = "
DECLARE
    saved int := 0;
BEGIN
    INSERT INTO t VALUES (1, 'outer');
    BEGIN
        INSERT INTO t VALUES (2, 'inner');
        RAISE EXCEPTION 'boom';
    EXCEPTION WHEN OTHERS THEN
        saved := 99;
    END;
    RETURN saved;
END";
    let mut caller = FunctionCaller::new(session);
    let result = caller
        .call_source(source, &[], OID_INT4, &[])
        .expect("function runs");
    assert_eq!(result.value, Datum::Int4(99));
    assert_eq!(caller.session().savepoint_depth(), 0);
    let rows = caller
        .session_mut()
        .run("SELECT id FROM t ORDER BY id", &[])
        .unwrap()
        .rows;
    assert_eq!(rows, vec![vec![Datum::Int4(1)]]);
}

#[test]
fn savepoint_rolls_back_updates_and_deletes() {
    let (_dir, mut session) = session("savepoint_dml");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b')", &[])
        .unwrap();
    let savepoint = session.savepoint();
    session.run("UPDATE t SET name = 'z'", &[]).unwrap();
    session.run("DELETE FROM t WHERE id = 1", &[]).unwrap();
    assert_eq!(ints(&mut session, "SELECT id FROM t ORDER BY id"), vec![2]);
    session.rollback_to(savepoint);
    session.release(savepoint);
    assert_eq!(
        text_rows(&mut session, "SELECT id, name FROM t ORDER BY id"),
        vec![
            vec![Datum::Int4(1), Datum::Text("a".into())],
            vec![Datum::Int4(2), Datum::Text("b".into())],
        ]
    );
}

#[test]
fn writes_assign_a_transaction_id_and_reads_do_not() {
    let (_dir, mut session) = session("xid");
    create_table(&mut session);
    session.run("SELECT 1", &[]).unwrap();
    assert!(session.transaction_xid().is_none());
    session.run("INSERT INTO t VALUES (1, 'a')", &[]).unwrap();
    assert!(session.transaction_xid().is_some());
    session.commit().unwrap();
    assert!(session.transaction_xid().is_none());
}

#[test]
fn unknown_relation_is_undefined_table() {
    let (_dir, mut session) = session("unknown_relation");
    let error = session.run("SELECT * FROM missing", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "42P01");
}

#[test]
fn unknown_column_is_undefined_column() {
    let (_dir, mut session) = session("unknown_column");
    create_table(&mut session);
    let error = session.run("SELECT nope FROM t", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "42703");
}

#[test]
fn syntax_error_is_reported() {
    let (_dir, mut session) = session("syntax");
    let error = session.run("SELECT FROM", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "42601");
}

#[test]
fn unsupported_statement_is_feature_not_supported() {
    let (_dir, mut session) = session("unsupported");
    let error = session.run("CREATE TABLE x (id int)", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "0A000");
}

#[test]
fn function_runs_end_to_end_over_heap() {
    let (_dir, mut session) = session("function_end_to_end");
    create_table(&mut session);
    let source = "
DECLARE
    total int := 0;
BEGIN
    INSERT INTO t VALUES (1, 'a');
    INSERT INTO t VALUES (2, 'b');
    SELECT count(*) INTO total FROM t;
    RETURN total;
END";
    let mut caller = FunctionCaller::new(session);
    let result = caller
        .call_source(source, &[], OID_INT4, &[])
        .expect("function runs");
    assert_eq!(result.value, Datum::Int4(2));
}

#[test]
fn function_caller_compiles_once_and_calls_twice() {
    let (_dir, mut session) = session("compile_once");
    create_table(&mut session);
    let mut caller = FunctionCaller::new(session);
    let mut function = caller
        .compile(
            "BEGIN INSERT INTO t VALUES ($1, 'x'); RETURN 1; END",
            &[OID_INT4],
            OID_INT4,
        )
        .unwrap();
    assert_eq!(
        caller.call(&mut function, &[Datum::Int4(1)]).unwrap().value,
        Datum::Int4(1)
    );
    assert_eq!(
        caller.call(&mut function, &[Datum::Int4(2)]).unwrap().value,
        Datum::Int4(1)
    );
    assert_eq!(
        caller
            .session_mut()
            .run("SELECT id FROM t ORDER BY id", &[])
            .unwrap()
            .rows,
        vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]
    );
}

#[test]
fn successive_functions_share_the_session() {
    let (_dir, mut session) = session("nested_functions");
    create_table(&mut session);
    let mut caller = FunctionCaller::new(session);
    caller
        .call_source(
            "BEGIN INSERT INTO t VALUES (5, 'first'); RETURN 1; END",
            &[],
            OID_INT4,
            &[],
        )
        .unwrap();
    let result = caller
        .call_source(
            "DECLARE n int; BEGIN SELECT count(*) INTO n FROM t; RETURN n; END",
            &[],
            OID_INT4,
            &[],
        )
        .unwrap();
    assert_eq!(result.value, Datum::Int4(1));
}

#[test]
fn commit_makes_rows_visible_to_the_next_statement() {
    let (_dir, mut session) = session("commit");
    create_table(&mut session);
    session.run("INSERT INTO t VALUES (1, 'a')", &[]).unwrap();
    session.commit().unwrap();
    assert_eq!(ints(&mut session, "SELECT id FROM t ORDER BY id"), vec![1]);
    session.run("INSERT INTO t VALUES (2, 'b')", &[]).unwrap();
    assert_eq!(
        ints(&mut session, "SELECT id FROM t ORDER BY id"),
        vec![1, 2]
    );
}

#[test]
fn rollback_hides_rows_from_later_statements() {
    let (_dir, mut session) = session("rollback");
    create_table(&mut session);
    session.run("INSERT INTO t VALUES (1, 'a')", &[]).unwrap();
    session.rollback().unwrap();
    assert!(ints(&mut session, "SELECT id FROM t ORDER BY id").is_empty());
    session.run("INSERT INTO t VALUES (2, 'b')", &[]).unwrap();
    assert_eq!(ints(&mut session, "SELECT id FROM t ORDER BY id"), vec![2]);
}

#[test]
fn update_with_parameter() {
    let (_dir, mut session) = session("update_param");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b')", &[])
        .unwrap();
    let result = session
        .run(
            "UPDATE t SET name = $1 WHERE id = $2 RETURNING id, name",
            &[Datum::Text("z".into()), Datum::Int4(2)],
        )
        .unwrap();
    assert_eq!(result.command_tag, "UPDATE 1");
    assert_eq!(
        result.rows,
        vec![vec![Datum::Int4(2), Datum::Text("z".into())]]
    );
}

#[test]
fn aggregate_counts_rows() {
    let (_dir, mut session) = session("aggregate");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')", &[])
        .unwrap();
    let rows = text_rows(&mut session, "SELECT count(*) FROM t");
    assert_eq!(rows, vec![vec![Datum::Int8(3)]]);
}

#[test]
fn multiple_statements_return_the_last_result() {
    let (_dir, mut session) = session("multi_statement");
    create_table(&mut session);
    let result = session
        .run(
            "INSERT INTO t VALUES (1, 'a'); INSERT INTO t VALUES (2, 'b');",
            &[],
        )
        .unwrap();
    assert_eq!(result.command_tag, "INSERT 0 1");
    assert_eq!(
        ints(&mut session, "SELECT id FROM t ORDER BY id"),
        vec![1, 2]
    );
}

#[test]
fn get_diagnostics_reports_row_count() {
    let (_dir, mut session) = session("diagnostics");
    create_table(&mut session);
    let source = "
DECLARE
    affected int;
BEGIN
    INSERT INTO t VALUES (1, 'a');
    INSERT INTO t VALUES (2, 'b');
    UPDATE t SET name = 'z';
    GET DIAGNOSTICS affected = ROW_COUNT;
    RETURN affected;
END";
    let mut caller = FunctionCaller::new(session);
    let result = caller
        .call_source(source, &[], OID_INT4, &[])
        .expect("function runs");
    assert_eq!(result.value, Datum::Int4(2));
}

#[test]
fn parameter_in_where_clause_filters_rows() {
    let (_dir, mut session) = session("where_param");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')", &[])
        .unwrap();
    let rows = session
        .run(
            "SELECT id FROM t WHERE id > $1 ORDER BY id",
            &[Datum::Int4(1)],
        )
        .unwrap()
        .rows;
    assert_eq!(rows, vec![vec![Datum::Int4(2)], vec![Datum::Int4(3)]]);
}

#[test]
fn savepoint_after_error_can_be_released() {
    let (_dir, mut session) = session("savepoint_error");
    create_table(&mut session);
    let savepoint = session.savepoint();
    let error = session.run("SELECT * FROM missing", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "42P01");
    session.rollback_to(savepoint);
    session.release(savepoint);
    assert_eq!(session.savepoint_depth(), 0);
    session.run("INSERT INTO t VALUES (1, 'a')", &[]).unwrap();
    assert_eq!(ints(&mut session, "SELECT id FROM t ORDER BY id"), vec![1]);
}

#[test]
fn statement_state_records_the_last_error() {
    let (_dir, mut session) = session("statement_state");
    create_table(&mut session);
    let error = session.run("SELECT nope FROM t", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "42703");
    let state = session.last_statement().expect("state");
    assert!(state.is_error());
    assert_eq!(state.sqlstate.as_deref(), Some("42703"));
    assert_eq!(session.last_sqlstate(), Some("42703"));
}

#[test]
fn relation_oid_resolves_created_tables() {
    let (_dir, mut session) = session("relation_oid");
    let oid = create_table(&mut session);
    assert_eq!(session.relation_oid("t").unwrap(), oid);
    assert_eq!(
        session.relation_oid("missing").unwrap_err().sqlstate(),
        "42P01"
    );
}

#[test]
fn null_parameter_in_predicate_matches_nothing() {
    let (_dir, mut session) = session("null_predicate");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b')", &[])
        .unwrap();
    let rows = session
        .run("SELECT id FROM t WHERE id = $1", &[Datum::Null])
        .unwrap()
        .rows;
    assert!(rows.is_empty());
}
