//! End-to-end tests for the SPI bridge over real heap relations.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_catalog::Oid;
use rusty_plpgsql::{PlpgsqlFunction, Spi};
use rusty_types::datetime::Date;
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_DATE, OID_INT4, OID_TEXT};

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
    let error = session.run("SET search_path = public", &[]).unwrap_err();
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

// -- DDL ------------------------------------------------------------------

#[test]
fn create_table_through_dynamic_sql() {
    let (_dir, mut session) = session("ddl_create");
    let result = session
        .run("CREATE TABLE created (id int, name text)", &[])
        .unwrap();
    assert_eq!(result.command_tag, "CREATE TABLE");
    let oid = session.relation_oid("created").unwrap();
    assert!(session.catalog().relation_by_oid(oid).is_ok());
    session
        .run("INSERT INTO created VALUES (1, 'a')", &[])
        .unwrap();
    assert_eq!(
        text_rows(&mut session, "SELECT id, name FROM created"),
        vec![vec![Datum::Int4(1), Datum::Text("a".into())]]
    );
}

#[test]
fn create_table_if_not_exists_is_idempotent() {
    let (_dir, mut session) = session("ddl_if_not_exists");
    session.run("CREATE TABLE t (id int)", &[]).unwrap();
    session
        .run("CREATE TABLE IF NOT EXISTS t (id int)", &[])
        .unwrap();
    assert!(session.relation_oid("t").unwrap().value() > 0);
}

#[test]
fn create_table_twice_is_duplicate_relation() {
    let (_dir, mut session) = session("ddl_duplicate");
    session.run("CREATE TABLE t (id int)", &[]).unwrap();
    let error = session.run("CREATE TABLE t (id int)", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "42P07");
}

#[test]
fn create_and_drop_index_through_sql() {
    let (_dir, mut session) = session("ddl_index");
    create_table(&mut session);
    let result = session.run("CREATE INDEX t_id_idx ON t (id)", &[]).unwrap();
    assert_eq!(result.command_tag, "CREATE INDEX");
    assert!(
        session
            .catalog()
            .indexes()
            .any(|index| index.name == "t_id_idx")
    );
    let result = session.run("DROP INDEX t_id_idx", &[]).unwrap();
    assert_eq!(result.command_tag, "DROP INDEX");
    assert!(
        !session
            .catalog()
            .indexes()
            .any(|index| index.name == "t_id_idx")
    );
}

#[test]
fn drop_table_removes_relation_and_storage() {
    let (_dir, mut session) = session("ddl_drop");
    session.run("CREATE TABLE doomed (id int)", &[]).unwrap();
    let oid = session.relation_oid("doomed").unwrap();
    session.run("INSERT INTO doomed VALUES (1)", &[]).unwrap();
    let result = session.run("DROP TABLE doomed", &[]).unwrap();
    assert_eq!(result.command_tag, "DROP TABLE");
    assert!(session.relation_oid("doomed").is_err());
    assert!(
        !session
            .data_dir()
            .join("base")
            .join(oid.value().to_string())
            .exists()
    );
}

#[test]
fn drop_table_if_exists_is_idempotent() {
    let (_dir, mut session) = session("ddl_drop_if_exists");
    session.run("DROP TABLE IF EXISTS missing", &[]).unwrap();
    let error = session.run("DROP TABLE missing", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "42P01");
}

#[test]
fn alter_table_add_and_drop_column() {
    let (_dir, mut session) = session("ddl_alter");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b')", &[])
        .unwrap();
    session
        .run("ALTER TABLE t ADD COLUMN extra text", &[])
        .unwrap();
    assert_eq!(
        text_rows(&mut session, "SELECT id, name, extra FROM t ORDER BY id"),
        vec![
            vec![Datum::Int4(1), Datum::Text("a".into()), Datum::Null],
            vec![Datum::Int4(2), Datum::Text("b".into()), Datum::Null],
        ]
    );
    session
        .run("INSERT INTO t VALUES (3, 'c', 'x')", &[])
        .unwrap();
    session.run("ALTER TABLE t DROP COLUMN extra", &[]).unwrap();
    assert_eq!(
        text_rows(&mut session, "SELECT id, name FROM t ORDER BY id"),
        vec![
            vec![Datum::Int4(1), Datum::Text("a".into())],
            vec![Datum::Int4(2), Datum::Text("b".into())],
            vec![Datum::Int4(3), Datum::Text("c".into())],
        ]
    );
}

#[test]
fn truncate_table_removes_rows() {
    let (_dir, mut session) = session("ddl_truncate");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b')", &[])
        .unwrap();
    let result = session.run("TRUNCATE t", &[]).unwrap();
    assert_eq!(result.command_tag, "TRUNCATE TABLE");
    assert!(ints(&mut session, "SELECT id FROM t").is_empty());
    session.run("INSERT INTO t VALUES (3, 'c')", &[]).unwrap();
    assert_eq!(ints(&mut session, "SELECT id FROM t"), vec![3]);
}

#[test]
fn comment_is_recorded() {
    let (_dir, mut session) = session("ddl_comment");
    create_table(&mut session);
    let result = session.run("COMMENT ON TABLE t IS 'hello'", &[]).unwrap();
    assert_eq!(result.command_tag, "COMMENT");
    assert_eq!(session.comment("TABLE", "t"), Some("hello"));
    session.run("COMMENT ON TABLE t IS NULL", &[]).unwrap();
    assert_eq!(session.comment("TABLE", "t"), None);
}

#[test]
fn savepoint_rolls_back_ddl() {
    let (_dir, mut session) = session("ddl_savepoint");
    let savepoint = session.savepoint();
    session.run("CREATE TABLE transient (id int)", &[]).unwrap();
    assert!(session.relation_oid("transient").is_ok());
    session.rollback_to(savepoint);
    session.release(savepoint);
    assert!(session.relation_oid("transient").is_err());
    session.run("CREATE TABLE transient (id int)", &[]).unwrap();
}

// -- Cursors --------------------------------------------------------------

fn declare_numbers(session: &mut SpiSession) {
    session
        .run(
            "DECLARE numbers CURSOR FOR SELECT id FROM t ORDER BY id",
            &[],
        )
        .unwrap();
}

#[test]
fn cursor_fetch_next_and_close() {
    let (_dir, mut session) = session("cursor_next");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b')", &[])
        .unwrap();
    declare_numbers(&mut session);
    assert_eq!(session.open_cursors(), vec!["numbers".to_owned()]);
    let first = session.run("FETCH NEXT FROM numbers", &[]).unwrap();
    assert_eq!(first.command_tag, "FETCH 1");
    assert_eq!(first.rows, vec![vec![Datum::Int4(1)]]);
    let second = session.run("FETCH numbers", &[]).unwrap();
    assert_eq!(second.rows, vec![vec![Datum::Int4(2)]]);
    let closed = session.run("CLOSE numbers", &[]).unwrap();
    assert_eq!(closed.command_tag, "CLOSE CURSOR");
    assert!(session.open_cursors().is_empty());
}

#[test]
fn cursor_fetch_all_and_backward() {
    let (_dir, mut session) = session("cursor_all");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')", &[])
        .unwrap();
    declare_numbers(&mut session);
    let all = session.run("FETCH FORWARD ALL FROM numbers", &[]).unwrap();
    assert_eq!(all.command_tag, "FETCH 3");
    let back = session.run("FETCH BACKWARD 2 FROM numbers", &[]).unwrap();
    assert_eq!(back.command_tag, "FETCH 2");
    assert_eq!(back.rows, vec![vec![Datum::Int4(3)], vec![Datum::Int4(2)]]);
}

#[test]
fn cursor_move_does_not_return_rows() {
    let (_dir, mut session) = session("cursor_move");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')", &[])
        .unwrap();
    declare_numbers(&mut session);
    let moved = session.run("MOVE FORWARD 2 FROM numbers", &[]).unwrap();
    assert_eq!(moved.command_tag, "MOVE 2");
    assert!(moved.rows.is_empty());
    let fetched = session.run("FETCH NEXT FROM numbers", &[]).unwrap();
    assert_eq!(fetched.rows, vec![vec![Datum::Int4(3)]]);
}

#[test]
fn cursor_unknown_name_is_invalid_cursor_name() {
    let (_dir, mut session) = session("cursor_missing");
    let error = session.run("FETCH missing", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "34000");
    let error = session.run("CLOSE missing", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "34000");
}

#[test]
fn with_hold_cursor_survives_commit() {
    let (_dir, mut session) = session("cursor_hold");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b')", &[])
        .unwrap();
    session
        .run(
            "DECLARE held CURSOR WITH HOLD FOR SELECT id FROM t ORDER BY id",
            &[],
        )
        .unwrap();
    session.run("FETCH 1 FROM held", &[]).unwrap();
    session.commit().unwrap();
    assert_eq!(session.open_cursors(), vec!["held".to_owned()]);
    let rows = session.run("FETCH NEXT FROM held", &[]).unwrap();
    assert_eq!(rows.rows, vec![vec![Datum::Int4(2)]]);
}

#[test]
fn plain_cursor_is_closed_by_commit() {
    let (_dir, mut session) = session("cursor_commit");
    create_table(&mut session);
    session.run("INSERT INTO t VALUES (1, 'a')", &[]).unwrap();
    declare_numbers(&mut session);
    session.commit().unwrap();
    assert!(session.open_cursors().is_empty());
    let error = session.run("FETCH numbers", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "34000");
}

#[test]
fn cursor_position_is_restored_by_savepoint() {
    let (_dir, mut session) = session("cursor_savepoint");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')", &[])
        .unwrap();
    declare_numbers(&mut session);
    session.run("FETCH NEXT FROM numbers", &[]).unwrap();
    let savepoint = session.savepoint();
    session.run("FETCH 2 FROM numbers", &[]).unwrap();
    session.rollback_to(savepoint);
    session.release(savepoint);
    let rows = session.run("FETCH NEXT FROM numbers", &[]).unwrap();
    assert_eq!(rows.rows, vec![vec![Datum::Int4(2)]]);
}

// -- Parameter inference --------------------------------------------------

#[test]
fn parameter_inference_uses_column_type() {
    let (_dir, mut session) = session("infer_int");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, '1'), (2, 'b')", &[])
        .unwrap();
    let rows = session
        .run("SELECT id FROM t WHERE id = $1", &[Datum::Text("2".into())])
        .unwrap()
        .rows;
    assert_eq!(rows, vec![vec![Datum::Int4(2)]]);
}

#[test]
fn parameter_inference_for_text_column() {
    let (_dir, mut session) = session("infer_text");
    create_table(&mut session);
    session
        .run("INSERT INTO t VALUES (1, '7'), (2, 'b')", &[])
        .unwrap();
    let rows = session
        .run("SELECT id FROM t WHERE name = $1", &[Datum::Int4(7)])
        .unwrap()
        .rows;
    assert_eq!(rows, vec![vec![Datum::Int4(1)]]);
}

#[test]
fn parameter_inference_for_date_column() {
    let (_dir, mut session) = session("infer_date");
    session.create_table("d", &[("day", OID_DATE)]).unwrap();
    session
        .run(
            "INSERT INTO d VALUES ($1)",
            &[Datum::Date(Date::from_ymd(2024, 1, 2).unwrap())],
        )
        .unwrap();
    let rows = session
        .run(
            "SELECT day FROM d WHERE day = $1",
            &[Datum::Text("2024-01-02".into())],
        )
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].to_string(), "2024-01-02");
}

#[test]
fn parameter_inference_from_insert_target() {
    let (_dir, mut session) = session("infer_insert");
    create_table(&mut session);
    let result = session
        .run(
            "INSERT INTO t VALUES ($1, $2) RETURNING id, name",
            &[Datum::Text("9".into()), Datum::Int4(5)],
        )
        .unwrap();
    assert_eq!(
        result.rows,
        vec![vec![Datum::Int4(9), Datum::Text("5".into())]]
    );
}

// -- SETOF and batching ---------------------------------------------------

#[test]
fn setof_function_returns_every_row() {
    let (_dir, session) = session("setof");
    let source = "
DECLARE
    i int;
BEGIN
    FOR i IN 1..3 LOOP
        RETURN NEXT i;
    END LOOP;
    RETURN;
END";
    let mut caller = FunctionCaller::new(session);
    let result = caller.call_source(source, &[], OID_INT4, &[]).unwrap();
    assert_eq!(result.rows.len(), 3);
    assert_eq!(result.rows[0], vec![Datum::Int4(1)]);
    assert_eq!(result.rows[2], vec![Datum::Int4(3)]);
}

#[test]
fn row_mode_flattens_every_batch() {
    let (_dir, mut session) = session("row_mode");
    create_table(&mut session);
    session
        .run(
            "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd'), (5, 'e')",
            &[],
        )
        .unwrap();
    session.set_batch_size(1);
    let rows = session
        .run("SELECT id FROM t ORDER BY id", &[])
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 5);
}

// -- Nested SPI -----------------------------------------------------------

#[test]
fn nested_function_calls_through_perform() {
    let (_dir, mut session) = session("nested_call");
    create_table(&mut session);
    let mut caller = FunctionCaller::new(session);
    let inner = PlpgsqlFunction::compile(
        "BEGIN INSERT INTO t VALUES (1, 'inner'); INSERT INTO t VALUES (2, 'inner'); RETURN 2; END",
        &[],
        OID_INT4,
    )
    .unwrap();
    caller.register("inner_fn", inner);
    let outer = "
DECLARE
    affected int;
BEGIN
    PERFORM inner_fn();
    GET DIAGNOSTICS affected = ROW_COUNT;
    RETURN affected;
END";
    let result = caller.call_source(outer, &[], OID_INT4, &[]).unwrap();
    assert_eq!(result.value, Datum::Int4(1));
    assert_eq!(caller.session().call_depth(), 0);
    assert_eq!(caller.session().savepoint_depth(), 0);
    assert_eq!(
        caller
            .session_mut()
            .run("SELECT count(*) FROM t", &[])
            .unwrap()
            .rows,
        vec![vec![Datum::Int8(2)]]
    );
}

#[test]
fn nested_two_levels_share_the_session() {
    let (_dir, mut session) = session("nested_two_levels");
    create_table(&mut session);
    let mut caller = FunctionCaller::new(session);
    let innermost = PlpgsqlFunction::compile(
        "BEGIN INSERT INTO t VALUES (1, 'deep'); RETURN 1; END",
        &[],
        OID_INT4,
    )
    .unwrap();
    caller.register("innermost_fn", innermost);
    let middle =
        PlpgsqlFunction::compile("BEGIN PERFORM innermost_fn(); RETURN 1; END", &[], OID_INT4)
            .unwrap();
    caller.register("middle_fn", middle);
    let result = caller
        .call_source(
            "BEGIN PERFORM middle_fn(); RETURN 1; END",
            &[],
            OID_INT4,
            &[],
        )
        .unwrap();
    assert_eq!(result.value, Datum::Int4(1));
    assert_eq!(caller.session().call_depth(), 0);
    assert_eq!(
        caller
            .session_mut()
            .run("SELECT count(*) FROM t", &[])
            .unwrap()
            .rows,
        vec![vec![Datum::Int8(1)]]
    );
}

// -- Error mapping --------------------------------------------------------

#[test]
fn division_by_zero_maps_to_22012() {
    let (_dir, mut session) = session("error_division");
    let error = session.run("SELECT 1 / 0", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "22012");
}

#[test]
fn drop_missing_index_maps_to_42704() {
    let (_dir, mut session) = session("error_drop_index");
    let error = session.run("DROP INDEX missing_idx", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "42704");
}

#[test]
fn alter_missing_table_maps_to_42p01() {
    let (_dir, mut session) = session("error_alter");
    let error = session
        .run("ALTER TABLE missing ADD COLUMN x int", &[])
        .unwrap_err();
    assert_eq!(error.sqlstate(), "42P01");
}

#[test]
fn bridge_error_exposes_sqlstate_and_message() {
    let error = SpiBridgeError::Parameter {
        number: 1,
        message: "cannot be converted".to_owned(),
    };
    assert_eq!(error.sqlstate(), "42804");
    assert!(error.to_string().contains("parameter $1"));
    let spi = error.into_spi_error();
    assert_eq!(spi.sqlstate, "42804");
}

#[test]
fn plpgsql_execute_runs_ddl() {
    let (_dir, session) = session("plpgsql_ddl");
    let mut caller = FunctionCaller::new(session);
    let source = "
BEGIN
    EXECUTE 'CREATE TABLE made (id int, name text)';
    EXECUTE 'INSERT INTO made VALUES (1, ''a'')';
    RETURN 1;
END";
    let result = caller.call_source(source, &[], OID_INT4, &[]).unwrap();
    assert_eq!(result.value, Datum::Int4(1));
    assert!(caller.session().relation_oid("made").is_ok());
    assert_eq!(
        caller
            .session_mut()
            .run("SELECT id, name FROM made", &[])
            .unwrap()
            .rows,
        vec![vec![Datum::Int4(1), Datum::Text("a".into())]]
    );
}

// -- Scroll cursors -------------------------------------------------------

fn numbers(session: &mut SpiSession) {
    create_table(session);
    session
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')", &[])
        .unwrap();
}

#[test]
fn scroll_fetch_prior() {
    let (_dir, mut session) = session("scroll_prior");
    numbers(&mut session);
    declare_numbers(&mut session);
    session.run("FETCH 3 FROM numbers", &[]).unwrap();
    let rows = session.run("FETCH PRIOR FROM numbers", &[]).unwrap();
    assert_eq!(rows.command_tag, "FETCH 1");
    assert_eq!(rows.rows, vec![vec![Datum::Int4(3)]]);
}

#[test]
fn scroll_fetch_first_and_last() {
    let (_dir, mut session) = session("scroll_first_last");
    numbers(&mut session);
    declare_numbers(&mut session);
    let first = session.run("FETCH FIRST FROM numbers", &[]).unwrap();
    assert_eq!(first.rows, vec![vec![Datum::Int4(1)]]);
    let last = session.run("FETCH LAST FROM numbers", &[]).unwrap();
    assert_eq!(last.rows, vec![vec![Datum::Int4(3)]]);
}

#[test]
fn scroll_fetch_absolute() {
    let (_dir, mut session) = session("scroll_absolute");
    numbers(&mut session);
    declare_numbers(&mut session);
    let second = session.run("FETCH ABSOLUTE 2 FROM numbers", &[]).unwrap();
    assert_eq!(second.rows, vec![vec![Datum::Int4(2)]]);
    let last = session.run("FETCH ABSOLUTE -1 FROM numbers", &[]).unwrap();
    assert_eq!(last.rows, vec![vec![Datum::Int4(3)]]);
    let before = session.run("FETCH ABSOLUTE 0 FROM numbers", &[]).unwrap();
    assert!(before.rows.is_empty());
    let out_of_range = session.run("FETCH ABSOLUTE 10 FROM numbers", &[]).unwrap();
    assert!(out_of_range.rows.is_empty());
}

#[test]
fn scroll_fetch_relative() {
    let (_dir, mut session) = session("scroll_relative");
    numbers(&mut session);
    declare_numbers(&mut session);
    session.run("FETCH 2 FROM numbers", &[]).unwrap();
    let next = session.run("FETCH RELATIVE 1 FROM numbers", &[]).unwrap();
    assert_eq!(next.rows, vec![vec![Datum::Int4(3)]]);
    let previous = session.run("FETCH RELATIVE -1 FROM numbers", &[]).unwrap();
    assert_eq!(previous.rows, vec![vec![Datum::Int4(2)]]);
}

#[test]
fn scroll_backward_at_start_returns_nothing() {
    let (_dir, mut session) = session("scroll_start");
    numbers(&mut session);
    declare_numbers(&mut session);
    let rows = session.run("FETCH BACKWARD 5 FROM numbers", &[]).unwrap();
    assert!(rows.rows.is_empty());
    assert_eq!(rows.command_tag, "FETCH 0");
}

#[test]
fn scroll_forward_past_end_returns_remaining_rows() {
    let (_dir, mut session) = session("scroll_end");
    numbers(&mut session);
    declare_numbers(&mut session);
    session.run("FETCH 1 FROM numbers", &[]).unwrap();
    let rows = session.run("FETCH FORWARD 100 FROM numbers", &[]).unwrap();
    assert_eq!(rows.command_tag, "FETCH 2");
    let after = session.run("FETCH FORWARD 1 FROM numbers", &[]).unwrap();
    assert!(after.rows.is_empty());
}

#[test]
fn scroll_fetch_zero_returns_current_row() {
    let (_dir, mut session) = session("scroll_zero");
    numbers(&mut session);
    declare_numbers(&mut session);
    session.run("FETCH 2 FROM numbers", &[]).unwrap();
    let rows = session.run("FETCH 0 FROM numbers", &[]).unwrap();
    assert_eq!(rows.rows, vec![vec![Datum::Int4(2)]]);
}

#[test]
fn empty_cursor_fetch_all_returns_nothing() {
    let (_dir, mut session) = session("scroll_empty");
    create_table(&mut session);
    declare_numbers(&mut session);
    let rows = session.run("FETCH ALL FROM numbers", &[]).unwrap();
    assert_eq!(rows.command_tag, "FETCH 0");
    assert!(rows.rows.is_empty());
    let backward = session.run("FETCH BACKWARD ALL FROM numbers", &[]).unwrap();
    assert!(backward.rows.is_empty());
}

#[test]
fn no_scroll_cursor_rejects_backward_fetch() {
    let (_dir, mut session) = session("scroll_forbidden");
    numbers(&mut session);
    session
        .run(
            "DECLARE fixed NO SCROLL CURSOR FOR SELECT id FROM t ORDER BY id",
            &[],
        )
        .unwrap();
    session.run("FETCH 2 FROM fixed", &[]).unwrap();
    let error = session.run("FETCH PRIOR FROM fixed", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "55000");
    let error = session.run("FETCH BACKWARD 1 FROM fixed", &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "55000");
}

#[test]
fn move_absolute_repositions_the_portal() {
    let (_dir, mut session) = session("scroll_move_absolute");
    numbers(&mut session);
    declare_numbers(&mut session);
    let moved = session.run("MOVE ABSOLUTE 2 FROM numbers", &[]).unwrap();
    assert_eq!(moved.command_tag, "MOVE 1");
    assert!(moved.rows.is_empty());
    let fetched = session.run("FETCH NEXT FROM numbers", &[]).unwrap();
    assert_eq!(fetched.rows, vec![vec![Datum::Int4(3)]]);
}

// -- WITH HOLD ------------------------------------------------------------

#[test]
fn hold_materializes_remaining_rows_on_commit() {
    let (_dir, mut session) = session("hold_materialize");
    numbers(&mut session);
    session
        .run(
            "DECLARE held CURSOR WITH HOLD FOR SELECT id FROM t ORDER BY id",
            &[],
        )
        .unwrap();
    session.run("FETCH 1 FROM held", &[]).unwrap();
    session.commit().unwrap();
    let portal = session.cursor("held").expect("held portal");
    assert_eq!(portal.position(), 0);
    assert_eq!(portal.rows().len(), 2);
    assert_eq!(
        session.run("FETCH ALL FROM held", &[]).unwrap().rows,
        vec![vec![Datum::Int4(2)], vec![Datum::Int4(3)]]
    );
}

#[test]
fn hold_cursor_is_closed_by_close() {
    let (_dir, mut session) = session("hold_close");
    numbers(&mut session);
    session
        .run(
            "DECLARE held CURSOR WITH HOLD FOR SELECT id FROM t ORDER BY id",
            &[],
        )
        .unwrap();
    session.commit().unwrap();
    assert!(session.portal_memory_used() > 0);
    session.run("CLOSE held", &[]).unwrap();
    assert!(session.open_cursors().is_empty());
    assert_eq!(session.portal_memory_used(), 0);
}

// -- Portal memory --------------------------------------------------------

#[test]
fn portal_memory_is_released_on_close() {
    let (_dir, mut session) = session("portal_memory");
    numbers(&mut session);
    assert_eq!(session.portal_memory_used(), 0);
    declare_numbers(&mut session);
    assert!(session.portal_memory_used() > 0);
    session.run("CLOSE numbers", &[]).unwrap();
    assert_eq!(session.portal_memory_used(), 0);
}

#[test]
fn portal_memory_budget_is_enforced() {
    let (_dir, mut session) = session("portal_budget");
    numbers(&mut session);
    session.set_portal_memory_limit(64).unwrap();
    let error = session
        .run("DECLARE big CURSOR FOR SELECT id, name FROM t", &[])
        .unwrap_err();
    assert_eq!(error.sqlstate(), "53200");
    assert!(session.open_cursors().is_empty());
    session.set_portal_memory_limit(1_000_000).unwrap();
    declare_numbers(&mut session);
    assert!(session.portal_memory_used() > 0);
}

#[test]
fn lowering_the_budget_below_usage_is_rejected() {
    let (_dir, mut session) = session("portal_budget_lower");
    numbers(&mut session);
    declare_numbers(&mut session);
    let used = session.portal_memory_used();
    let error = session.set_portal_memory_limit(used - 1).unwrap_err();
    assert_eq!(error.sqlstate(), "53200");
    assert_eq!(session.portal_memory_limit(), Some(64 * 1024 * 1024));
}

// -- Dynamic cursor SQL ---------------------------------------------------

#[test]
fn open_cursor_for_execute_uses_dynamic_sql() {
    let (_dir, session) = session("dynamic_open");
    let mut caller = FunctionCaller::new(session);
    caller
        .session_mut()
        .run("CREATE TABLE t (id int, name text)", &[])
        .unwrap();
    caller
        .session_mut()
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b')", &[])
        .unwrap();
    let source = "
DECLARE
    c refcursor;
    picked int;
BEGIN
    OPEN c FOR EXECUTE 'SELECT id FROM t ORDER BY id';
    FETCH c INTO picked;
    CLOSE c;
    RETURN picked;
END";
    let result = caller.call_source(source, &[], OID_INT4, &[]).unwrap();
    assert_eq!(result.value, Datum::Int4(1));
}

#[test]
fn return_query_execute_returns_rows() {
    let (_dir, session) = session("dynamic_return");
    let mut caller = FunctionCaller::new(session);
    caller
        .session_mut()
        .run("CREATE TABLE t (id int, name text)", &[])
        .unwrap();
    caller
        .session_mut()
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')", &[])
        .unwrap();
    let source = "BEGIN RETURN QUERY EXECUTE 'SELECT id FROM t ORDER BY id'; END";
    let result = caller.call_source(source, &[], OID_INT4, &[]).unwrap();
    assert_eq!(result.rows.len(), 3);
    assert_eq!(result.rows[2], vec![Datum::Int4(3)]);
}

#[test]
fn return_query_execute_with_using_binds_parameters() {
    let (_dir, session) = session("dynamic_return_using");
    let mut caller = FunctionCaller::new(session);
    caller
        .session_mut()
        .run("CREATE TABLE t (id int, name text)", &[])
        .unwrap();
    caller
        .session_mut()
        .run("INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')", &[])
        .unwrap();
    let source =
        "BEGIN RETURN QUERY EXECUTE 'SELECT id FROM t WHERE id > $1 ORDER BY id' USING 1; END";
    let result = caller.call_source(source, &[], OID_INT4, &[]).unwrap();
    assert_eq!(result.rows.len(), 2);
    assert_eq!(result.rows[0], vec![Datum::Int4(2)]);
}

// -- Cursor-relative updates ---------------------------------------------

#[test]
fn update_current_of_is_rejected() {
    let (_dir, mut session) = session("current_of");
    numbers(&mut session);
    declare_numbers(&mut session);
    let error = session
        .run("UPDATE t SET name = 'z' WHERE CURRENT OF numbers", &[])
        .unwrap_err();
    assert_eq!(error.sqlstate(), "0A000");
    assert!(error.message().contains("CURRENT OF"));
}
