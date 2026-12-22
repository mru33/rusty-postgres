//! Tests for nested PL/pgSQL calls through a [`FunctionResolver`].

use std::collections::HashMap;

use rusty_plpgsql::{
    CallResult, FunctionResolver, FunctionSignature, MemorySpi, ParamDef, PlpgsqlError,
    PlpgsqlFunction, Spi,
};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT2, OID_INT4, OID_TEXT};

/// A resolver holding a small schema of compiled functions.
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

    fn signature(&self, name: &str) -> FunctionSignature {
        self.signatures
            .iter()
            .find(|signature| signature.name == name)
            .cloned()
            .expect("signature registered")
    }

    fn invoke(
        &mut self,
        name: &str,
        args: &[Datum],
        spi: &mut MemorySpi,
    ) -> Result<CallResult, PlpgsqlError> {
        let signature = self.signature(name);
        self.call(signature, args, spi)
    }
}

impl FunctionResolver for Schema {
    fn resolve(&self, name: &str, arg_types: &[u32]) -> Option<FunctionSignature> {
        self.signatures
            .iter()
            .find(|signature| {
                signature.name == name && signature.arg_types.len() == arg_types.len()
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
        self.functions.insert(signature.name.clone(), function);
        outcome
    }
}

fn function(name: &str, source: &str, params: &[ParamDef], return_type: u32) -> PlpgsqlFunction {
    PlpgsqlFunction::compile_with_params(source, params, return_type)
        .unwrap_or_else(|error| panic!("{name} compiles: {error}"))
        .with_name(name)
}

fn int_function(name: &str, source: &str) -> PlpgsqlFunction {
    function(name, source, &[], OID_INT4)
}

#[test]
fn calls_another_function() {
    let mut schema = Schema::new();
    schema.add(
        function(
            "inner_fn",
            "BEGIN RETURN x * 2; END",
            &[ParamDef::new("x", OID_INT4)],
            OID_INT4,
        ),
        FunctionSignature::new("inner_fn", vec![OID_INT4], OID_INT4),
    );
    schema.add(
        int_function("outer", "BEGIN RETURN inner_fn(21); END"),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    let result = schema.invoke("outer", &[], &mut spi).unwrap();
    assert_eq!(result.value, Datum::Int4(42));
}

#[test]
fn mutual_recursion_hits_depth_limit() {
    let mut schema = Schema::new();
    schema.add(
        function(
            "f1",
            "BEGIN RETURN f2(x + 1); END",
            &[ParamDef::new("x", OID_INT4)],
            OID_INT4,
        )
        .with_max_depth(4),
        FunctionSignature::new("f1", vec![OID_INT4], OID_INT4),
    );
    schema.add(
        function(
            "f2",
            "BEGIN RETURN f1(x + 1); END",
            &[ParamDef::new("x", OID_INT4)],
            OID_INT4,
        )
        .with_max_depth(4),
        FunctionSignature::new("f2", vec![OID_INT4], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    let error = schema
        .invoke("f1", &[Datum::Int4(1)], &mut spi)
        .unwrap_err();
    assert_eq!(error.sqlstate, "54001");
}

#[test]
fn self_recursion_hits_depth_limit() {
    let mut schema = Schema::new();
    schema.add(
        function(
            "f",
            "BEGIN RETURN f(x + 1); END",
            &[ParamDef::new("x", OID_INT4)],
            OID_INT4,
        )
        .with_max_depth(3),
        FunctionSignature::new("f", vec![OID_INT4], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    let error = schema.invoke("f", &[Datum::Int4(1)], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "54001");
}

#[test]
fn exception_caught_by_caller() {
    let mut schema = Schema::new();
    schema.add(
        int_function("inner_fn", "BEGIN RAISE EXCEPTION 'from inner'; END"),
        FunctionSignature::new("inner_fn", vec![], OID_INT4),
    );
    schema.add(
        int_function(
            "outer",
            "DECLARE x int;
             BEGIN
                 BEGIN
                     x := inner_fn();
                 EXCEPTION WHEN OTHERS THEN
                     RETURN 1;
                 END;
                 RETURN 0;
             END",
        ),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    assert_eq!(
        schema.invoke("outer", &[], &mut spi).unwrap().value,
        Datum::Int4(1)
    );
}

#[test]
fn setof_rows_collected_from_return_next() {
    let mut schema = Schema::new();
    schema.add(
        int_function(
            "inner_fn",
            "BEGIN RETURN NEXT 10; RETURN NEXT 20; RETURN 0; END",
        ),
        FunctionSignature::new("inner_fn", vec![], OID_INT4).with_setof(),
    );
    schema.add(
        int_function(
            "outer",
            "DECLARE x int; BEGIN x := inner_fn(); RETURN 5; END",
        ),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    let result = schema.invoke("outer", &[], &mut spi).unwrap();
    assert_eq!(result.value, Datum::Int4(5));
    assert_eq!(
        result.rows,
        vec![vec![Datum::Int4(10)], vec![Datum::Int4(20)]]
    );
}

#[test]
fn setof_rows_collected_from_return_query() {
    let mut spi = MemorySpi::new();
    spi.create_table("items", &[("id", OID_INT4)]);
    spi.insert_row("items", vec![Datum::Int4(2)]).unwrap();
    spi.insert_row("items", vec![Datum::Int4(1)]).unwrap();

    let mut schema = Schema::new();
    schema.add(
        int_function(
            "inner_fn",
            "BEGIN RETURN QUERY SELECT id FROM items ORDER BY id; RETURN 0; END",
        ),
        FunctionSignature::new("inner_fn", vec![], OID_INT4).with_setof(),
    );
    schema.add(
        int_function(
            "outer",
            "DECLARE x int; BEGIN x := inner_fn(); RETURN 9; END",
        ),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let result = schema.invoke("outer", &[], &mut spi).unwrap();
    assert_eq!(result.value, Datum::Int4(9));
    assert_eq!(
        result.rows,
        vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]
    );
}

#[test]
fn argument_type_mismatch_is_reported() {
    let mut schema = Schema::new();
    schema.add(
        function(
            "inner_fn",
            "BEGIN RETURN x; END",
            &[ParamDef::new("x", OID_INT4)],
            OID_INT4,
        ),
        FunctionSignature::new("inner_fn", vec![OID_INT4], OID_INT4),
    );
    schema.add(
        int_function("outer", "BEGIN RETURN inner_fn(ARRAY[1, 2]); END"),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    let error = schema.invoke("outer", &[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "42846");
}

#[test]
fn argument_coercion_widens_smallint() {
    let mut schema = Schema::new();
    schema.add(
        function(
            "inner_fn",
            "BEGIN RETURN x * 2; END",
            &[ParamDef::new("x", OID_INT4)],
            OID_INT4,
        ),
        FunctionSignature::new("inner_fn", vec![OID_INT4], OID_INT4),
    );
    schema.add(
        int_function("outer", "BEGIN RETURN inner_fn(2::smallint); END"),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    assert_eq!(
        schema.invoke("outer", &[], &mut spi).unwrap().value,
        Datum::Int4(4)
    );
    let _ = OID_INT2;
}

#[test]
fn out_parameter_single() {
    let mut schema = Schema::new();
    schema.add(
        function(
            "out_single",
            "BEGIN result := 7; END",
            &[ParamDef::out("result", OID_INT4)],
            OID_INT4,
        ),
        FunctionSignature::new("out_single", vec![], OID_INT4)
            .with_out_params(vec![ParamDef::out("result", OID_INT4)]),
    );
    schema.add(
        int_function("outer", "BEGIN RETURN out_single(); END"),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    assert_eq!(
        schema.invoke("outer", &[], &mut spi).unwrap().value,
        Datum::Int4(7)
    );
}

#[test]
fn out_parameters_composite() {
    let mut schema = Schema::new();
    schema.add(
        function(
            "pair",
            "BEGIN a := 1; b := 2; END",
            &[ParamDef::out("a", OID_INT4), ParamDef::out("b", OID_INT4)],
            OID_INT4,
        ),
        FunctionSignature::new("pair", vec![], OID_INT4).with_out_params(vec![
            ParamDef::out("a", OID_INT4),
            ParamDef::out("b", OID_INT4),
        ]),
    );
    schema.add(
        function("outer", "BEGIN RETURN pair(); END", &[], 0),
        FunctionSignature::new("outer", vec![], 0),
    );
    let mut spi = MemorySpi::new();
    assert_eq!(
        schema.invoke("outer", &[], &mut spi).unwrap().value,
        Datum::Array(vec![Datum::Int4(1), Datum::Int4(2)])
    );
}

#[test]
fn inout_parameter() {
    let mut schema = Schema::new();
    schema.add(
        function(
            "double_it",
            "BEGIN x := x * 2; END",
            &[ParamDef::inout("x", OID_INT4)],
            OID_INT4,
        ),
        FunctionSignature::new("double_it", vec![OID_INT4], OID_INT4)
            .with_out_params(vec![ParamDef::inout("x", OID_INT4)]),
    );
    schema.add(
        int_function("outer", "BEGIN RETURN double_it(21); END"),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    assert_eq!(
        schema.invoke("outer", &[], &mut spi).unwrap().value,
        Datum::Int4(42)
    );
}

#[test]
fn get_diagnostics_after_nested_call() {
    let mut schema = Schema::new();
    schema.add(
        int_function("inner_fn", "BEGIN RETURN 5; END"),
        FunctionSignature::new("inner_fn", vec![], OID_INT4),
    );
    schema.add(
        int_function(
            "outer",
            "DECLARE v int; n int;
             BEGIN
                 v := inner_fn();
                 GET DIAGNOSTICS n = ROW_COUNT;
                 RETURN n;
             END",
        ),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    assert_eq!(
        schema.invoke("outer", &[], &mut spi).unwrap().value,
        Datum::Int4(1)
    );
}

#[test]
fn resolver_returning_none_is_undefined_function() {
    let mut schema = Schema::new();
    schema.add(
        int_function("outer", "BEGIN RETURN missing(1); END"),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    let error = schema.invoke("outer", &[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "42883");
}

#[test]
fn context_stack_names_the_function_and_line() {
    let mut schema = Schema::new();
    schema.add(
        int_function("inner_fn", "BEGIN\n    RAISE EXCEPTION 'boom';\nEND"),
        FunctionSignature::new("inner_fn", vec![], OID_INT4),
    );
    schema.add(
        int_function("outer", "BEGIN RETURN inner_fn(); END"),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    let error = schema.invoke("outer", &[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "P0001");
    assert!(
        error
            .context
            .iter()
            .any(|entry| entry.starts_with("PL/pgSQL function inner_fn line ")),
        "context was {:?}",
        error.context
    );
}

#[test]
fn nested_notice_propagates() {
    let mut schema = Schema::new();
    schema.add(
        int_function("inner_fn", "BEGIN RAISE NOTICE 'from inner'; RETURN 1; END"),
        FunctionSignature::new("inner_fn", vec![], OID_INT4),
    );
    schema.add(
        int_function("outer", "BEGIN RETURN inner_fn(); END"),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    let result = schema.invoke("outer", &[], &mut spi).unwrap();
    assert_eq!(result.notices.len(), 1);
    assert_eq!(result.notices[0].message, "from inner");
}

#[test]
fn nested_exception_propagates_when_uncaught() {
    let mut schema = Schema::new();
    schema.add(
        int_function("inner_fn", "BEGIN RAISE EXCEPTION 'uncaught'; END"),
        FunctionSignature::new("inner_fn", vec![], OID_INT4),
    );
    schema.add(
        int_function("outer", "BEGIN RETURN inner_fn(); END"),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    let error = schema.invoke("outer", &[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "P0001");
    assert_eq!(error.message, "uncaught");
}

#[test]
fn call_without_resolver_reports_undefined_function() {
    let mut function = int_function("solo", "DECLARE x int; BEGIN x := nope(1); RETURN x; END");
    let mut spi = MemorySpi::new();
    let error = function.call(&[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "42883");
}

#[test]
fn resolve_sees_actual_argument_types() {
    struct Recording {
        seen: std::cell::RefCell<Vec<Vec<u32>>>,
    }
    impl FunctionResolver for Recording {
        fn resolve(&self, _name: &str, arg_types: &[u32]) -> Option<FunctionSignature> {
            self.seen.borrow_mut().push(arg_types.to_vec());
            Some(FunctionSignature::new("echo", vec![OID_INT4], OID_INT4))
        }
        fn call(
            &mut self,
            _signature: FunctionSignature,
            args: &[Datum],
            _spi: &mut dyn Spi,
        ) -> Result<CallResult, PlpgsqlError> {
            Ok(CallResult {
                value: args.first().cloned().unwrap_or(Datum::Null),
                rows: Vec::new(),
                notices: Vec::new(),
            })
        }
    }
    let mut resolver = Recording {
        seen: std::cell::RefCell::new(Vec::new()),
    };
    let mut function = int_function("outer", "BEGIN RETURN echo(1); END");
    let mut spi = MemorySpi::new();
    let result = function
        .call_with_resolver(&[], &mut spi, &mut resolver)
        .unwrap();
    assert_eq!(result.value, Datum::Int4(1));
    assert_eq!(resolver.seen.borrow().as_slice(), &[vec![OID_INT4]]);
}

#[test]
fn parameter_count_mismatch_is_an_error() {
    let mut schema = Schema::new();
    schema.add(
        function(
            "inner_fn",
            "BEGIN RETURN x; END",
            &[ParamDef::new("x", OID_INT4)],
            OID_INT4,
        ),
        FunctionSignature::new("inner_fn", vec![OID_INT4], OID_INT4),
    );
    schema.add(
        int_function("outer", "BEGIN RETURN inner_fn(); END"),
        FunctionSignature::new("outer", vec![], OID_INT4),
    );
    let mut spi = MemorySpi::new();
    let error = schema.invoke("outer", &[], &mut spi).unwrap_err();
    assert_eq!(error.sqlstate, "42883");
}

#[test]
fn boolean_and_text_signatures_are_independent() {
    let mut schema = Schema::new();
    schema.add(
        function(
            "pick",
            "BEGIN IF flag THEN RETURN t; END IF; RETURN ''; END",
            &[
                ParamDef::new("flag", OID_BOOL),
                ParamDef::new("t", OID_TEXT),
            ],
            OID_TEXT,
        ),
        FunctionSignature::new("pick", vec![OID_BOOL, OID_TEXT], OID_TEXT),
    );
    schema.add(
        function(
            "outer",
            "BEGIN RETURN pick(true, 'yes'); END",
            &[],
            OID_TEXT,
        ),
        FunctionSignature::new("outer", vec![], OID_TEXT),
    );
    let mut spi = MemorySpi::new();
    assert_eq!(
        schema.invoke("outer", &[], &mut spi).unwrap().value,
        Datum::Text("yes".into())
    );
}
