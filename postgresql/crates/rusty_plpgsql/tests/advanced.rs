//! Tests for procedures, named and default arguments, subqueries, sliced
//! `FOREACH`, bound cursors, `ASSERT` and polymorphic parameters.

use std::collections::HashMap;

use rusty_plpgsql::{
    CallResult, FunctionResolver, FunctionSignature, MemorySpi, ParamDef, PlpgsqlError,
    PlpgsqlFunction, RoutineKind, Spi, SpiError, SpiPlan, SpiResult, SpiSavepoint,
};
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

fn run_error(source: &str) -> PlpgsqlError {
    let mut function = compile(source, OID_INT4);
    let mut spi = MemorySpi::new();
    function.call(&[], &mut spi).expect_err("function fails")
}

fn items_spi() -> MemorySpi {
    let mut spi = MemorySpi::new();
    spi.create_table("items", &[("id", OID_INT4)]);
    spi.insert_row("items", vec![Datum::Int4(1)]).unwrap();
    spi.insert_row("items", vec![Datum::Int4(2)]).unwrap();
    spi
}

fn run_with_spi(source: &str, return_type: u32, spi: &mut MemorySpi) -> Datum {
    let mut function = compile(source, return_type);
    function.call(&[], spi).expect("function runs").value
}

// -- procedures ------------------------------------------------------------

/// SPI wrapper that records transaction control calls.
struct RecordingSpi {
    inner: MemorySpi,
    commits: usize,
    rollbacks: usize,
}

impl RecordingSpi {
    fn new() -> Self {
        Self {
            inner: MemorySpi::new(),
            commits: 0,
            rollbacks: 0,
        }
    }
}

impl Spi for RecordingSpi {
    fn prepare(&mut self, sql: &str, param_types: &[u32]) -> Result<SpiPlan, SpiError> {
        self.inner.prepare(sql, param_types)
    }

    fn execute(&mut self, plan: &SpiPlan, params: &[Datum]) -> Result<SpiResult, SpiError> {
        self.inner.execute(plan, params)
    }

    fn savepoint(&mut self) -> SpiSavepoint {
        self.inner.savepoint()
    }

    fn rollback_to(&mut self, savepoint: SpiSavepoint) {
        self.inner.rollback_to(savepoint);
    }

    fn release(&mut self, savepoint: SpiSavepoint) {
        self.inner.release(savepoint);
    }

    fn commit(&mut self) -> Result<(), SpiError> {
        self.commits += 1;
        self.inner.commit()
    }

    fn rollback(&mut self) -> Result<(), SpiError> {
        self.rollbacks += 1;
        self.inner.rollback()
    }
}

#[test]
fn procedure_returns_no_value() {
    let mut procedure = PlpgsqlFunction::compile_procedure("BEGIN RETURN; END", &[]).unwrap();
    assert_eq!(procedure.kind(), RoutineKind::Procedure);
    let mut spi = MemorySpi::new();
    let result = procedure.call(&[], &mut spi).unwrap();
    assert_eq!(result.value, Datum::Null);
    assert!(result.rows.is_empty());
}

#[test]
fn procedure_out_parameters_form_a_result_row() {
    let params = [ParamDef::out("a", OID_INT4), ParamDef::out("b", OID_TEXT)];
    let mut procedure =
        PlpgsqlFunction::compile_procedure("BEGIN a := 1; b := 'x'; END", &params).unwrap();
    let mut spi = MemorySpi::new();
    let result = procedure.call(&[], &mut spi).unwrap();
    assert_eq!(result.value, Datum::Null);
    assert_eq!(
        result.rows,
        vec![vec![Datum::Int4(1), Datum::Text("x".into())]]
    );
}

#[test]
fn procedure_commit_calls_the_spi_hook() {
    let mut procedure = PlpgsqlFunction::compile_procedure("BEGIN COMMIT; END", &[]).unwrap();
    let mut spi = RecordingSpi::new();
    procedure.call(&[], &mut spi).unwrap();
    assert_eq!(spi.commits, 1);
    assert_eq!(spi.rollbacks, 0);
}

#[test]
fn procedure_rollback_calls_the_spi_hook() {
    let mut procedure = PlpgsqlFunction::compile_procedure("BEGIN ROLLBACK; END", &[]).unwrap();
    let mut spi = RecordingSpi::new();
    procedure.call(&[], &mut spi).unwrap();
    assert_eq!(spi.rollbacks, 1);
    assert_eq!(spi.commits, 0);
}

#[test]
fn call_from_function_is_rejected() {
    let mut function = compile("BEGIN CALL p(); RETURN 1; END", OID_INT4);
    let mut spi = MemorySpi::new();
    let error = function.call(&[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "0A000");
}

#[test]
fn commit_in_function_is_still_rejected() {
    let error = run_error("BEGIN COMMIT; END");
    assert_eq!(error.sqlstate, "2D000");
}

// -- resolver-backed named and default arguments ---------------------------

struct Schema {
    functions: HashMap<String, PlpgsqlFunction>,
    signatures: Vec<FunctionSignature>,
}

impl Schema {
    fn new() -> Self {
        Self {
            functions: HashMap::new(),
            signatures: Vec::new(),
        }
    }

    fn add(&mut self, function: PlpgsqlFunction, signature: FunctionSignature) {
        self.functions.insert(signature.name.clone(), function);
        self.signatures.push(signature);
    }

    fn invoke(
        &mut self,
        name: &str,
        args: &[Datum],
        spi: &mut MemorySpi,
    ) -> Result<CallResult, PlpgsqlError> {
        let signature = self
            .signatures
            .iter()
            .find(|signature| signature.name == name)
            .cloned()
            .expect("signature registered");
        self.call(signature, args, spi)
    }
}

impl FunctionResolver for Schema {
    fn resolve(&self, name: &str, arg_types: &[u32]) -> Option<FunctionSignature> {
        self.signatures
            .iter()
            .find(|signature| {
                signature.name == name && signature.arg_types.len() >= arg_types.len()
            })
            .cloned()
    }

    fn call(
        &mut self,
        signature: FunctionSignature,
        args: &[Datum],
        spi: &mut dyn Spi,
    ) -> Result<CallResult, PlpgsqlError> {
        let Some(mut function) = self.functions.remove(&signature.name) else {
            return Err(PlpgsqlError::new(
                "42883",
                format!("function {} does not exist", signature.name),
            ));
        };
        self.functions
            .insert(signature.name.clone(), function.clone());
        let outcome = function.call_with_resolver_dyn(args, spi, self);
        self.functions.insert(signature.name, function);
        outcome
    }
}

fn int_function(name: &str, source: &str) -> PlpgsqlFunction {
    PlpgsqlFunction::compile(source, &[], OID_INT4)
        .unwrap_or_else(|error| panic!("{name} compiles: {error}"))
        .with_name(name)
}

fn sum2_schema() -> Schema {
    let mut schema = Schema::new();
    schema.add(
        PlpgsqlFunction::compile_with_params(
            "BEGIN RETURN a + b; END",
            &[ParamDef::new("a", OID_INT4), ParamDef::new("b", OID_INT4)],
            OID_INT4,
        )
        .unwrap()
        .with_name("sum2"),
        FunctionSignature::new("sum2", vec![OID_INT4, OID_INT4], OID_INT4)
            .with_arg_names(vec!["a".into(), "b".into()])
            .with_arg_defaults(vec![Some("1".into()), Some("10".into())]),
    );
    schema
}

fn call_sum2(body: &str) -> Result<CallResult, PlpgsqlError> {
    let mut schema = sum2_schema();
    schema.add(
        int_function("outer", body),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    schema.invoke("outer", &[], &mut spi)
}

#[test]
fn named_arguments_are_reordered() {
    let result = call_sum2("BEGIN RETURN sum2(b => 2, a => 1); END").unwrap();
    assert_eq!(result.value, Datum::Int4(3));
}

#[test]
fn positional_then_named_arguments() {
    let result = call_sum2("BEGIN RETURN sum2(1, b => 2); END").unwrap();
    assert_eq!(result.value, Datum::Int4(3));
}

#[test]
fn default_argument_is_used_for_a_missing_trailing_parameter() {
    let result = call_sum2("BEGIN RETURN sum2(1); END").unwrap();
    assert_eq!(result.value, Datum::Int4(11));
}

#[test]
fn named_argument_can_fill_an_earlier_default() {
    let result = call_sum2("BEGIN RETURN sum2(b => 5); END").unwrap();
    assert_eq!(result.value, Datum::Int4(6));
}

#[test]
fn unknown_named_argument_is_42883() {
    let error = call_sum2("BEGIN RETURN sum2(c => 1); END").unwrap_err();
    assert_eq!(error.sqlstate, "42883");
}

#[test]
fn duplicate_argument_is_42725() {
    let error = call_sum2("BEGIN RETURN sum2(1, a => 2); END").unwrap_err();
    assert_eq!(error.sqlstate, "42725");
}

#[test]
fn too_many_arguments_is_42883() {
    let error = call_sum2("BEGIN RETURN sum2(1, 2, 3); END").unwrap_err();
    assert_eq!(error.sqlstate, "42883");
}

#[test]
fn positional_after_named_is_a_syntax_error() {
    let error = call_sum2("BEGIN RETURN sum2(a => 1, 2); END").unwrap_err();
    assert_eq!(error.sqlstate, "42601");
}

#[test]
fn resolver_polymorphic_signature_binds_actual_type() {
    let mut schema = Schema::new();
    schema.add(
        PlpgsqlFunction::compile_with_params(
            "BEGIN RETURN x; END",
            &[ParamDef::new("x", rusty_plpgsql::OID_ANYELEMENT)],
            rusty_plpgsql::OID_ANYELEMENT,
        )
        .unwrap(),
        FunctionSignature::new(
            "echo_any",
            vec![rusty_plpgsql::OID_ANYELEMENT],
            rusty_plpgsql::OID_ANYELEMENT,
        ),
    );
    schema.add(
        int_function("outer", "BEGIN RETURN echo_any(5); END"),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    assert_eq!(
        schema.invoke("outer", &[], &mut spi).unwrap().value,
        Datum::Int4(5)
    );
}

#[test]
fn procedure_calls_another_procedure() {
    let mut schema = Schema::new();
    schema.add(
        PlpgsqlFunction::compile_procedure("BEGIN RAISE NOTICE 'from callee'; END", &[]).unwrap(),
        FunctionSignature::new("notify_proc", vec![], 0).with_procedure(),
    );
    schema.add(
        PlpgsqlFunction::compile_procedure("BEGIN CALL notify_proc(); END", &[]).unwrap(),
        FunctionSignature::new("caller_proc", vec![], 0).with_procedure(),
    );
    let mut spi = MemorySpi::new();
    let result = schema.invoke("caller_proc", &[], &mut spi).unwrap();
    assert_eq!(result.notices.len(), 1);
    assert_eq!(result.notices[0].message, "from callee");
}

// -- subqueries ------------------------------------------------------------

#[test]
fn scalar_subquery_value() {
    let mut spi = items_spi();
    let value = run_with_spi(
        "DECLARE x int;
         BEGIN
             x := (SELECT id FROM items WHERE id = 2);
             RETURN x;
         END",
        OID_INT4,
        &mut spi,
    );
    assert_eq!(value, Datum::Int4(2));
}

#[test]
fn scalar_subquery_without_rows_is_null() {
    let mut spi = items_spi();
    let value = run_with_spi(
        "BEGIN RETURN (SELECT id FROM items WHERE id = 99) IS NULL; END",
        OID_BOOL,
        &mut spi,
    );
    assert_eq!(value, Datum::Bool(true));
}

#[test]
fn scalar_subquery_with_many_rows_is_21000() {
    let mut spi = items_spi();
    let mut function = compile("BEGIN RETURN (SELECT id FROM items); END", OID_INT4);
    let error = function.call(&[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "21000");
}

#[test]
fn exists_subquery() {
    let mut spi = items_spi();
    let value = run_with_spi(
        "BEGIN
             IF EXISTS (SELECT id FROM items WHERE id = 1) THEN
                 RETURN 1;
             END IF;
             RETURN 0;
         END",
        OID_INT4,
        &mut spi,
    );
    assert_eq!(value, Datum::Int4(1));
}

#[test]
fn in_subquery_honours_nulls() {
    let mut spi = items_spi();
    spi.insert_row("items", vec![Datum::Null]).unwrap();
    assert_eq!(
        run_with_spi(
            "BEGIN RETURN 1 IN (SELECT id FROM items); END",
            OID_BOOL,
            &mut spi
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        run_with_spi(
            "BEGIN RETURN 3 IN (SELECT id FROM items); END",
            OID_BOOL,
            &mut spi
        ),
        Datum::Null
    );
    assert_eq!(
        run_with_spi(
            "BEGIN RETURN 3 NOT IN (SELECT id FROM items); END",
            OID_BOOL,
            &mut spi
        ),
        Datum::Null
    );
    assert_eq!(
        run_with_spi(
            "BEGIN RETURN 4 NOT IN (SELECT id FROM items WHERE id IS NOT NULL); END",
            OID_BOOL,
            &mut spi
        ),
        Datum::Bool(true)
    );
}

#[test]
fn any_all_subqueries() {
    let mut spi = items_spi();
    assert_eq!(
        run_with_spi(
            "BEGIN RETURN 2 = ANY (SELECT id FROM items); END",
            OID_BOOL,
            &mut spi
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        run_with_spi(
            "BEGIN RETURN 2 > ALL (SELECT id FROM items WHERE id < 2); END",
            OID_BOOL,
            &mut spi
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        run_with_spi(
            "BEGIN RETURN 1 = ANY (SELECT id FROM items WHERE false); END",
            OID_BOOL,
            &mut spi
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        run_with_spi(
            "BEGIN RETURN 1 = ALL (SELECT id FROM items WHERE false); END",
            OID_BOOL,
            &mut spi
        ),
        Datum::Bool(true)
    );
}

#[test]
fn subqueries_combine_in_one_expression() {
    assert_eq!(
        run("BEGIN RETURN (SELECT 1) + (SELECT 2); END"),
        Datum::Int4(3)
    );
}

// -- FOREACH SLICE ---------------------------------------------------------

#[test]
fn foreach_slice_one_over_2d_array() {
    let value = run("DECLARE total int := 0;
         BEGIN
             FOREACH r SLICE 1 IN ARRAY ARRAY[[1, 2], [3, 4]] LOOP
                 total := total + r[1] + r[2];
             END LOOP;
             RETURN total;
         END");
    assert_eq!(value, Datum::Int4(10));
}

#[test]
fn foreach_slice_two_yields_the_whole_array() {
    let value = run("DECLARE total int := 0;
         BEGIN
             FOREACH whole SLICE 2 IN ARRAY ARRAY[[1, 2], [3, 4]] LOOP
                 total := total + whole[1][1] + whole[2][2];
             END LOOP;
             RETURN total;
         END");
    assert_eq!(value, Datum::Int4(5));
}

#[test]
fn foreach_slice_zero_flattens_to_elements() {
    let value = run("DECLARE total int := 0;
         BEGIN
             FOREACH v SLICE 0 IN ARRAY ARRAY[[1, 2], [3, 4]] LOOP
                 total := total + v;
             END LOOP;
             RETURN total;
         END");
    assert_eq!(value, Datum::Int4(10));
}

// -- bound cursors and ASSERT ----------------------------------------------

#[test]
fn open_cursor_with_arguments() {
    let mut spi = items_spi();
    let value = run_with_spi(
        "DECLARE
             c CURSOR (wanted int) FOR SELECT id FROM items WHERE id = wanted;
             v int;
         BEGIN
             OPEN c(2);
             FETCH c INTO v;
             CLOSE c;
             RETURN v;
         END",
        OID_INT4,
        &mut spi,
    );
    assert_eq!(value, Datum::Int4(2));
}

#[test]
fn open_cursor_with_wrong_argument_count_errors() {
    let mut spi = items_spi();
    let mut function = compile(
        "DECLARE
             c CURSOR (wanted int) FOR SELECT id FROM items WHERE id = wanted;
         BEGIN
             OPEN c(1, 2);
             RETURN 0;
         END",
        OID_INT4,
    );
    let error = function.call(&[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "42883");
}

#[test]
fn assert_passes() {
    assert_eq!(run("BEGIN ASSERT 1 = 1; RETURN 1; END"), Datum::Int4(1));
}

#[test]
fn assert_fails_with_p0004() {
    let error = run_error("BEGIN ASSERT 1 = 2, 'nope'; END");
    assert_eq!(error.sqlstate, "P0004");
    assert_eq!(error.message, "nope");
}

#[test]
fn assert_null_fails() {
    let error = run_error("BEGIN ASSERT NULL; END");
    assert_eq!(error.sqlstate, "P0004");
}

// -- polymorphic parameters -----------------------------------------------

#[test]
fn anyelement_parameter_keeps_the_argument_type() {
    let mut function = PlpgsqlFunction::compile_with_params(
        "BEGIN RETURN x; END",
        &[ParamDef::new("x", rusty_plpgsql::OID_ANYELEMENT)],
        rusty_plpgsql::OID_ANYELEMENT,
    )
    .unwrap();
    let mut spi = MemorySpi::new();
    assert_eq!(
        function.call(&[Datum::Int4(5)], &mut spi).unwrap().value,
        Datum::Int4(5)
    );
    assert_eq!(
        function
            .call(&[Datum::Text("hello".into())], &mut spi)
            .unwrap()
            .value,
        Datum::Text("hello".into())
    );
}

#[test]
fn anyarray_parameter_binds_the_element_type() {
    let mut function = PlpgsqlFunction::compile_with_params(
        "BEGIN RETURN x[1]; END",
        &[ParamDef::new("x", rusty_plpgsql::OID_ANYARRAY)],
        rusty_plpgsql::OID_ANYELEMENT,
    )
    .unwrap();
    let mut spi = MemorySpi::new();
    let result = function
        .call(
            &[Datum::Array(vec![Datum::Int4(7), Datum::Int4(8)])],
            &mut spi,
        )
        .unwrap();
    assert_eq!(result.value, Datum::Int4(7));
}

#[test]
fn anyarray_parameter_and_return_type() {
    let mut function = PlpgsqlFunction::compile_with_params(
        "BEGIN RETURN x; END",
        &[ParamDef::new("x", rusty_plpgsql::OID_ANYARRAY)],
        rusty_plpgsql::OID_ANYARRAY,
    )
    .unwrap();
    let mut spi = MemorySpi::new();
    let array = Datum::Array(vec![Datum::Int4(1), Datum::Int4(2)]);
    assert_eq!(
        function
            .call(std::slice::from_ref(&array), &mut spi)
            .unwrap()
            .value,
        array
    );
}

#[test]
fn procedure_inout_parameter_appears_in_the_row() {
    let params = [ParamDef::inout("x", OID_INT4), ParamDef::out("y", OID_TEXT)];
    let mut procedure =
        PlpgsqlFunction::compile_procedure("BEGIN x := x + 1; y := 'done'; END", &params).unwrap();
    let mut spi = MemorySpi::new();
    let result = procedure.call(&[Datum::Int4(4)], &mut spi).unwrap();
    assert_eq!(result.value, Datum::Null);
    assert_eq!(
        result.rows,
        vec![vec![Datum::Int4(5), Datum::Text("done".into())]]
    );
}

#[test]
fn direct_call_default_parameter() {
    let mut function = PlpgsqlFunction::compile_with_params(
        "BEGIN RETURN a + b; END",
        &[
            ParamDef::new("a", OID_INT4),
            ParamDef::new("b", OID_INT4).with_default("10"),
        ],
        OID_INT4,
    )
    .unwrap();
    let mut spi = MemorySpi::new();
    assert_eq!(
        function.call(&[Datum::Int4(1)], &mut spi).unwrap().value,
        Datum::Int4(11)
    );
}
