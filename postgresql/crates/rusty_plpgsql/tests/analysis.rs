//! Tests for the static analysis pass.

use rusty_plpgsql::{
    AnalysisLevel, AnalysisMessage, CallResult, FunctionResolver, FunctionSignature, ParamDef,
    PlpgsqlAnalysis, PlpgsqlError, PlpgsqlFunction, Spi,
};
use rusty_types::oid::OID_INT4;

fn compile(source: &str) -> PlpgsqlFunction {
    PlpgsqlFunction::compile(source, &[], rusty_types::oid::OID_INT4).expect("compiles")
}

fn analyze(source: &str) -> PlpgsqlAnalysis {
    compile(source).analyze()
}

fn analyze_with_params(source: &str, params: &[ParamDef]) -> PlpgsqlAnalysis {
    PlpgsqlFunction::compile_with_params(source, params, OID_INT4)
        .expect("compiles")
        .analyze()
}

fn messages(analysis: &PlpgsqlAnalysis) -> Vec<&AnalysisMessage> {
    analysis.messages().collect()
}

fn has_message(analysis: &PlpgsqlAnalysis, needle: &str) -> bool {
    analysis
        .messages()
        .any(|message| message.message.contains(needle))
}

fn find_message<'a>(analysis: &'a PlpgsqlAnalysis, needle: &str) -> &'a AnalysisMessage {
    analysis
        .messages()
        .find(|message| message.message.contains(needle))
        .unwrap_or_else(|| panic!("no message containing {needle:?}: {:?}", messages(analysis)))
}

// -- unused variables and parameters ---------------------------------------

#[test]
fn unused_variable_is_a_warning() {
    let analysis = analyze("DECLARE x int; BEGIN RETURN 1; END");
    let message = find_message(&analysis, "never used");
    assert_eq!(message.level, AnalysisLevel::Warning);
    assert!(analysis.errors.is_empty());
}

#[test]
fn used_variable_has_no_warning() {
    let analysis = analyze("DECLARE x int := 1; BEGIN RETURN x; END");
    assert!(analysis.is_empty(), "{:?}", messages(&analysis));
}

#[test]
fn unused_parameter_is_a_warning() {
    let analysis = analyze_with_params("BEGIN RETURN 1; END", &[ParamDef::new("p", OID_INT4)]);
    assert!(has_message(&analysis, "parameter") || has_message(&analysis, "\"p\""));
}

#[test]
fn out_parameter_is_excluded() {
    let analysis = analyze_with_params("BEGIN NULL; END", &[ParamDef::out("o", OID_INT4)]);
    assert!(analysis.is_empty(), "{:?}", messages(&analysis));
}

#[test]
fn handler_only_variable_is_info() {
    let analysis = analyze(
        "DECLARE x int;
         BEGIN
             NULL;
         EXCEPTION WHEN OTHERS THEN
             PERFORM x;
         END",
    );
    let message = find_message(&analysis, "only referenced in exception handlers");
    assert_eq!(message.level, AnalysisLevel::Info);
}

// -- shadowing -------------------------------------------------------------

#[test]
fn shadowed_variable_is_a_warning() {
    let source = "DECLARE x int := 1;
         BEGIN
             DECLARE x int := 2;
             BEGIN
                 x := x + 1;
             END;
             RETURN x;
         END";
    let analysis = analyze(source);
    let message = find_message(&analysis, "shadows");
    assert_eq!(message.level, AnalysisLevel::Warning);
    assert!(
        message
            .context
            .iter()
            .any(|entry| entry.starts_with("line "))
    );
}

// -- unreachable code and loops -------------------------------------------

#[test]
fn unreachable_statement_after_return() {
    let analysis = analyze("BEGIN RETURN 1; RETURN 2; END");
    assert!(has_message(&analysis, "unreachable"));
}

#[test]
fn unreachable_statement_after_labeled_exit() {
    let analysis = analyze(
        "BEGIN
             <<blk>>
             BEGIN
                 EXIT blk;
                 RETURN 1;
             END blk;
             RETURN 0;
         END",
    );
    assert!(has_message(&analysis, "unreachable"));
}

#[test]
fn raise_with_handler_is_not_marked_unreachable() {
    let analysis = analyze(
        "BEGIN
             RAISE EXCEPTION 'boom';
             RETURN 1;
         EXCEPTION WHEN OTHERS THEN
             RETURN 0;
         END",
    );
    assert!(!has_message(&analysis, "unreachable"));
}

#[test]
fn loop_without_exit_is_a_warning() {
    let analysis = analyze("BEGIN LOOP NULL; END LOOP; END");
    assert!(has_message(&analysis, "can never terminate"));
}

#[test]
fn while_true_without_exit_is_a_warning() {
    let analysis = analyze("BEGIN WHILE true LOOP NULL; END LOOP; END");
    assert!(has_message(&analysis, "can never terminate"));
}

#[test]
fn while_true_with_exit_is_fine() {
    let analysis = analyze(
        "DECLARE i int := 0;
         BEGIN
             WHILE true LOOP
                 i := i + 1;
                 EXIT WHEN i > 2;
             END LOOP;
             RETURN i;
         END",
    );
    assert!(!has_message(&analysis, "can never terminate"));
}

// -- type checks -----------------------------------------------------------

#[test]
fn text_to_int_assignment_is_an_error() {
    let analysis = analyze("DECLARE x int; BEGIN x := 'abc'; RETURN x; END");
    let message = find_message(&analysis, "cannot assign");
    assert_eq!(message.level, AnalysisLevel::Error);
}

#[test]
fn incompatible_comparison_is_an_error() {
    let analysis = analyze("BEGIN IF 1 = 'a' THEN RETURN 1; END IF; RETURN 0; END");
    assert!(has_message(&analysis, "operator does not exist"));
}

#[test]
fn unknown_function_is_an_error() {
    let analysis = analyze("BEGIN RETURN no_such_function(1); END");
    let message = find_message(&analysis, "does not exist");
    assert_eq!(message.level, AnalysisLevel::Error);
}

#[test]
fn wrong_argument_count_is_an_error() {
    let analysis = analyze("BEGIN RETURN length(1, 2); END");
    assert!(has_message(&analysis, "wrong argument"));
}

#[test]
fn unknown_record_field_is_an_error() {
    let analysis = analyze(
        "DECLARE r record;
         BEGIN
             SELECT id, name INTO r FROM items;
             RETURN r.missing;
         END",
    );
    assert!(has_message(&analysis, "has no field"));
}

#[test]
fn known_record_field_is_fine() {
    let analysis = analyze(
        "DECLARE r record;
         BEGIN
             SELECT id, name INTO r FROM items;
             RETURN r.id;
         END",
    );
    assert!(analysis.errors.is_empty(), "{:?}", analysis.errors);
}

// -- exception handlers ----------------------------------------------------

#[test]
fn duplicate_exception_condition_is_a_warning() {
    let analysis = analyze(
        "BEGIN
             NULL;
         EXCEPTION
             WHEN division_by_zero THEN NULL;
             WHEN division_by_zero THEN NULL;
         END",
    );
    assert!(has_message(&analysis, "duplicate exception condition"));
}

#[test]
fn handler_after_others_is_unreachable() {
    let analysis = analyze(
        "BEGIN
             NULL;
         EXCEPTION
             WHEN OTHERS THEN NULL;
             WHEN division_by_zero THEN NULL;
         END",
    );
    assert!(has_message(&analysis, "unreachable after WHEN OTHERS"));
}

#[test]
fn raise_without_argument_outside_handler_is_an_error() {
    let analysis = analyze("BEGIN RAISE; END");
    assert!(has_message(&analysis, "RAISE without parameters"));
    assert!(analysis.has_errors());
}

#[test]
fn raise_without_argument_in_handler_is_fine() {
    let analysis = analyze(
        "BEGIN
             RAISE EXCEPTION 'boom';
         EXCEPTION WHEN OTHERS THEN
             RAISE;
         END",
    );
    assert!(!has_message(&analysis, "RAISE without parameters"));
}

// -- clean functions and levels -------------------------------------------

#[test]
fn valid_function_has_no_diagnostics() {
    let analysis = analyze(
        "DECLARE
             total int := 0;
             label text := 'sum';
         BEGIN
             FOR i IN 1..3 LOOP
                 total := total + i;
             END LOOP;
             BEGIN
                 RAISE NOTICE '% = %', label, total;
             EXCEPTION WHEN OTHERS THEN
                 RETURN 0;
             END;
             RETURN total;
         END",
    );
    assert!(analysis.is_empty(), "{:?}", messages(&analysis));
}

#[test]
fn levels_and_positions() {
    let source = "DECLARE x int; BEGIN RETURN 1; END";
    let analysis = analyze(source);
    let message = find_message(&analysis, "never used");
    assert_eq!(message.level, AnalysisLevel::Warning);
    assert_eq!(message.position, Some(source.find('x').unwrap()));
}

/// Resolver that knows one package function.
struct Package;

impl FunctionResolver for Package {
    fn resolve(&self, name: &str, arg_types: &[u32]) -> Option<FunctionSignature> {
        (name == "pkg.f" && arg_types.len() == 1)
            .then(|| FunctionSignature::new("pkg.f", vec![OID_INT4], OID_INT4))
    }

    fn call(
        &mut self,
        _signature: FunctionSignature,
        _args: &[rusty_types::datum::Datum],
        _spi: &mut dyn Spi,
    ) -> Result<CallResult, PlpgsqlError> {
        Err(PlpgsqlError::new("0A000", "not executed in analysis"))
    }
}

#[test]
fn resolver_allows_nested_call() {
    let function = compile("BEGIN RETURN pkg.f(1); END");
    let plain = function.analyze();
    assert!(has_message(&plain, "does not exist"));
    let resolved = function.analyze_with_resolver(&Package);
    assert!(resolved.is_empty(), "{:?}", messages(&resolved));
}
