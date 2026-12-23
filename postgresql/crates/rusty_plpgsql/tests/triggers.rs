//! Tests for trigger functions and stacked diagnostics.

use std::collections::HashMap;

use rusty_plpgsql::{
    CallResult, FunctionResolver, FunctionSignature, MemorySpi, ParamDef, PlpgsqlError,
    PlpgsqlFunction, Spi, TriggerContext, TriggerLevel, TriggerOp, TriggerResult, TriggerWhen,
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

fn trigger(source: &str) -> PlpgsqlFunction {
    PlpgsqlFunction::compile_trigger(source).expect("trigger compiles")
}

fn call_trigger(function: &mut PlpgsqlFunction, context: &TriggerContext) -> TriggerResult {
    let mut spi = MemorySpi::new();
    function
        .call_trigger(context, &mut spi)
        .expect("trigger runs")
}

fn row(fields: &[(&str, Datum)]) -> Vec<(String, Datum)> {
    fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

fn insert_context(new: Vec<(String, Datum)>) -> TriggerContext {
    TriggerContext::new(
        "trg",
        TriggerWhen::Before,
        TriggerLevel::Row,
        TriggerOp::Insert,
        1234,
        "items",
        "public",
    )
    .with_new(new)
}

// -- trigger functions -----------------------------------------------------

#[test]
fn before_insert_can_modify_new() {
    let mut function = trigger("BEGIN NEW.id := 42; RETURN NEW; END");
    let result = call_trigger(
        &mut function,
        &insert_context(row(&[
            ("id", Datum::Int4(0)),
            ("name", Datum::Text("a".into())),
        ])),
    );
    assert_eq!(
        result.row,
        Some(row(&[
            ("id", Datum::Int4(42)),
            ("name", Datum::Text("a".into()))
        ]))
    );
}

#[test]
fn before_update_can_modify_new() {
    let mut function = trigger("BEGIN NEW.name := upper(NEW.name); RETURN NEW; END");
    let context = TriggerContext::new(
        "trg",
        TriggerWhen::Before,
        TriggerLevel::Row,
        TriggerOp::Update,
        1234,
        "items",
        "public",
    )
    .with_old(row(&[
        ("id", Datum::Int4(1)),
        ("name", Datum::Text("old".into())),
    ]))
    .with_new(row(&[
        ("id", Datum::Int4(1)),
        ("name", Datum::Text("new".into())),
    ]));
    let result = call_trigger(&mut function, &context);
    assert_eq!(
        result.row,
        Some(row(&[
            ("id", Datum::Int4(1)),
            ("name", Datum::Text("NEW".into()))
        ]))
    );
}

#[test]
fn before_delete_returns_old() {
    let mut function = trigger("BEGIN OLD.name := 'gone'; RETURN OLD; END");
    let context = TriggerContext::new(
        "trg",
        TriggerWhen::Before,
        TriggerLevel::Row,
        TriggerOp::Delete,
        1234,
        "items",
        "public",
    )
    .with_old(row(&[
        ("id", Datum::Int4(7)),
        ("name", Datum::Text("x".into())),
    ]));
    let result = call_trigger(&mut function, &context);
    assert_eq!(
        result.row,
        Some(row(&[
            ("id", Datum::Int4(7)),
            ("name", Datum::Text("gone".into()))
        ]))
    );
}

#[test]
fn after_trigger_returning_null_suppresses_the_row() {
    let mut function = trigger("BEGIN RETURN NULL; END");
    let context = TriggerContext::new(
        "trg",
        TriggerWhen::After,
        TriggerLevel::Row,
        TriggerOp::Insert,
        1234,
        "items",
        "public",
    )
    .with_new(row(&[("id", Datum::Int4(1))]));
    let result = call_trigger(&mut function, &context);
    assert_eq!(result.row, None);
}

#[test]
fn statement_level_trigger_has_no_row() {
    let mut function = trigger(
        "BEGIN
             IF TG_LEVEL = 'STATEMENT' THEN
                 RETURN NULL;
             END IF;
             RETURN NEW;
         END",
    );
    let context = TriggerContext::new(
        "trg",
        TriggerWhen::After,
        TriggerLevel::Statement,
        TriggerOp::Insert,
        1234,
        "items",
        "public",
    );
    let result = call_trigger(&mut function, &context);
    assert_eq!(result.row, None);
}

#[test]
fn tg_argv_is_a_text_array() {
    let mut function = trigger(
        "BEGIN
             IF TG_ARGV[1] = 'alpha' AND TG_ARGV[2] = 'beta' THEN
                 RETURN NEW;
             END IF;
             RETURN NULL;
         END",
    );
    let context = insert_context(row(&[("id", Datum::Int4(1))]))
        .with_argv(vec!["alpha".to_owned(), "beta".to_owned()]);
    let result = call_trigger(&mut function, &context);
    assert!(result.row.is_some());
}

#[test]
fn tg_metadata_variables_are_available() {
    let mut function = trigger(
        "BEGIN
             IF TG_NAME = 'trg'
                AND TG_WHEN = 'BEFORE'
                AND TG_OP = 'INSERT'
                AND TG_TABLE_NAME = 'items'
                AND TG_TABLE_SCHEMA = 'public'
                AND TG_RELID IS NOT NULL
             THEN
                 RETURN NEW;
             END IF;
             RETURN NULL;
         END",
    );
    let result = call_trigger(
        &mut function,
        &insert_context(row(&[("id", Datum::Int4(1))])),
    );
    assert!(result.row.is_some());
}

#[test]
fn update_trigger_sees_old_and_new() {
    let mut function = trigger("BEGIN NEW.id := OLD.id + NEW.id; RETURN NEW; END");
    let context = TriggerContext::new(
        "trg",
        TriggerWhen::Before,
        TriggerLevel::Row,
        TriggerOp::Update,
        1234,
        "items",
        "public",
    )
    .with_old(row(&[("id", Datum::Int4(10))]))
    .with_new(row(&[("id", Datum::Int4(5))]));
    let result = call_trigger(&mut function, &context);
    assert_eq!(result.row, Some(row(&[("id", Datum::Int4(15))])));
}

#[test]
fn trigger_exception_can_be_caught() {
    let mut function = trigger(
        "BEGIN
             RAISE EXCEPTION 'boom';
         EXCEPTION WHEN OTHERS THEN
             RETURN NULL;
         END",
    );
    let result = call_trigger(
        &mut function,
        &insert_context(row(&[("id", Datum::Int4(1))])),
    );
    assert_eq!(result.row, None);
}

#[test]
fn trigger_returning_a_scalar_is_an_error() {
    let mut function = trigger("BEGIN RETURN 1; END");
    let mut spi = MemorySpi::new();
    let error = function
        .call_trigger(&insert_context(row(&[("id", Datum::Int4(1))])), &mut spi)
        .unwrap_err();
    assert_eq!(error.sqlstate, "42804");
}

// -- exception matching and stacked diagnostics ---------------------------

#[test]
fn exception_matching_by_sqlstate_class() {
    let value = run("BEGIN
             BEGIN
                 PERFORM 1 / 0;
             EXCEPTION WHEN SQLSTATE '22' THEN
                 RETURN 1;
             END;
         END");
    assert_eq!(value, Datum::Int4(1));
}

#[test]
fn exception_matching_by_named_condition() {
    let value = run("BEGIN
             BEGIN
                 PERFORM 1 / 0;
             EXCEPTION WHEN numeric_value_out_of_range OR division_by_zero THEN
                 RETURN 2;
             END;
         END");
    assert_eq!(value, Datum::Int4(2));
}

#[test]
fn get_stacked_diagnostics_exposes_fields() {
    let value = run_text(
        "DECLARE s text; m text; d text; h text; c text; k text; t text;
         BEGIN
             BEGIN
                 RAISE EXCEPTION 'boom'
                     USING DETAIL = 'detail', HINT = 'hint',
                           COLUMN = 'col', CONSTRAINT = 'con', TABLE = 'tab';
             EXCEPTION WHEN OTHERS THEN
                 GET STACKED DIAGNOSTICS
                     s = RETURNED_SQLSTATE,
                     m = MESSAGE_TEXT,
                     d = PG_EXCEPTION_DETAIL,
                     h = PG_EXCEPTION_HINT,
                     c = COLUMN_NAME,
                     k = CONSTRAINT_NAME,
                     t = TABLE_NAME;
                 RETURN s || ':' || m || ':' || d || ':' || h || ':' || c || ':' || k || ':' || t;
             END;
         END",
    );
    assert_eq!(
        value,
        Datum::Text("P0001:boom:detail:hint:col:con:tab".into())
    );
}

#[test]
fn get_stacked_diagnostics_outside_handler_is_0z002() {
    let error = run_error(
        "DECLARE x text;
         BEGIN
             GET STACKED DIAGNOSTICS x = MESSAGE_TEXT;
             RETURN 0;
         END",
    );
    assert_eq!(error.sqlstate, "0Z002");
}

// -- nested trigger call ---------------------------------------------------

struct TriggerResolver {
    function: Option<PlpgsqlFunction>,
    context: TriggerContext,
    called: usize,
}

impl FunctionResolver for TriggerResolver {
    fn resolve(&self, name: &str, arg_types: &[u32]) -> Option<FunctionSignature> {
        if name == "fire" && arg_types.is_empty() {
            Some(FunctionSignature::new("fire", vec![], OID_INT4))
        } else {
            None
        }
    }

    fn call(
        &mut self,
        _signature: FunctionSignature,
        _args: &[Datum],
        spi: &mut dyn Spi,
    ) -> Result<CallResult, PlpgsqlError> {
        self.called += 1;
        let context = self.context.clone();
        let mut function = self.function.take().expect("trigger present");
        let outcome = function.call_trigger_with_resolver_dyn(&context, spi, self);
        self.function = Some(function);
        let result = outcome?;
        let id = result
            .row
            .and_then(|fields| {
                fields
                    .into_iter()
                    .find(|(name, _)| name == "id")
                    .map(|(_, value)| value)
            })
            .unwrap_or(Datum::Null);
        Ok(CallResult {
            value: id,
            rows: Vec::new(),
            notices: result.notices,
        })
    }
}

#[test]
fn function_can_call_a_trigger_function_through_the_resolver() {
    let trigger = trigger("BEGIN NEW.id := NEW.id + 1; RETURN NEW; END");
    let mut resolver = TriggerResolver {
        function: Some(trigger),
        context: insert_context(row(&[("id", Datum::Int4(41))])),
        called: 0,
    };
    let mut caller = compile("BEGIN RETURN fire(); END", OID_INT4);
    let mut spi = MemorySpi::new();
    let result = caller
        .call_with_resolver(&[], &mut spi, &mut resolver)
        .unwrap();
    assert_eq!(result.value, Datum::Int4(42));
    assert_eq!(resolver.called, 1);
}

#[test]
fn package_qualified_names_reach_the_resolver() {
    struct Package {
        functions: HashMap<String, PlpgsqlFunction>,
    }
    impl FunctionResolver for Package {
        fn resolve(&self, name: &str, arg_types: &[u32]) -> Option<FunctionSignature> {
            (name == "pkg.double" && arg_types.len() == 1)
                .then(|| FunctionSignature::new("pkg.double", vec![OID_INT4], OID_INT4))
        }
        fn call(
            &mut self,
            signature: FunctionSignature,
            args: &[Datum],
            spi: &mut dyn Spi,
        ) -> Result<CallResult, PlpgsqlError> {
            let mut function = self.functions.remove(&signature.name).expect("function");
            let outcome = function.call_with_resolver_dyn(args, spi, self);
            self.functions.insert(signature.name, function);
            outcome
        }
    }
    let mut functions = HashMap::new();
    functions.insert(
        "pkg.double".to_owned(),
        PlpgsqlFunction::compile_with_params(
            "BEGIN RETURN x * 2; END",
            &[ParamDef::new("x", OID_INT4)],
            OID_INT4,
        )
        .unwrap(),
    );
    let mut resolver = Package { functions };
    let mut caller = compile("BEGIN RETURN pkg.double(21); END", OID_INT4);
    let mut spi = MemorySpi::new();
    assert_eq!(
        caller
            .call_with_resolver(&[], &mut spi, &mut resolver)
            .unwrap()
            .value,
        Datum::Int4(42)
    );
}
