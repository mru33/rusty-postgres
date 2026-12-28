//! Compilation and execution of PL/pgSQL functions.

use std::cell::Cell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use rusty_funcs::Registry;
use rusty_sql::ast::{Expr, ExprKind};
use rusty_sql::lexer::{Punct, Token, TokenKind, lex};
use rusty_sql::span::Span;
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_INT4, OID_INVALID, OID_TEXT};

use crate::analysis::PlpgsqlAnalysis;
use crate::ast::{
    AliasTarget, Block, Condition, CursorParam, DeclType, DiagnosticItem, ExceptionHandler,
    FetchDirection, IntoClause, Query, RaiseLevel, RaiseOptionKind, SqlStmt, Stmt, Target,
    TransactionKind,
};
use crate::error::{PlpgsqlError, Result, sqlstate};
use crate::eval::{EvalContext, eval};
use crate::parser::parse_program;
use crate::resolver::{FunctionResolver, FunctionSignature};
use crate::spi::{Spi, SpiResult};
use crate::trigger::TriggerContext;
use crate::types::{
    as_bool_or_false, as_i64, as_text_or_empty, coerce, func_error, is_array_type, is_polymorphic,
    resolve_polymorphic, type_oid_for_name,
};
use crate::value::{PlValue, Row};

/// Default recursion limit for nested PL/pgSQL calls.
pub const DEFAULT_MAX_DEPTH: usize = 50;

/// Default iteration limit for a single loop.
pub const DEFAULT_MAX_ITERATIONS: u64 = 1_000_000;

thread_local! {
    static CALL_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Decrements the thread's call depth when dropped.
struct DepthGuard;

impl DepthGuard {
    fn enter(max: usize) -> Result<Self> {
        CALL_DEPTH.with(|depth| {
            let next = depth.get() + 1;
            if next > max {
                Err(PlpgsqlError::new(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    format!("stack depth limit exceeded (maximum {max} nested PL/pgSQL calls)"),
                ))
            } else {
                depth.set(next);
                Ok(Self)
            }
        })
    }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        CALL_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// The direction of a function parameter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ParamMode {
    /// `IN`: passed by the caller and not returned.
    #[default]
    In,
    /// `OUT`: not passed by the caller and returned in the result.
    Out,
    /// `INOUT`: passed by the caller and returned in the result.
    InOut,
}

impl ParamMode {
    /// Returns `true` for `IN` and `INOUT`.
    #[must_use]
    pub const fn is_input(self) -> bool {
        matches!(self, Self::In | Self::InOut)
    }

    /// Returns `true` for `OUT` and `INOUT`.
    #[must_use]
    pub const fn is_output(self) -> bool {
        matches!(self, Self::Out | Self::InOut)
    }

    /// Returns the PostgreSQL parameter mode letter.
    #[must_use]
    pub const fn code(self) -> char {
        match self {
            Self::In => 'i',
            Self::Out => 'o',
            Self::InOut => 'b',
        }
    }
}

/// Whether a compiled body is a function or a procedure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RoutineKind {
    /// A function: returns a value and cannot run transaction control.
    #[default]
    Function,
    /// A procedure: invoked with `CALL`, may run `COMMIT`/`ROLLBACK`, and
    /// returns `OUT` parameters as a result row.
    Procedure,
    /// A trigger function: receives `TG_*` variables plus `NEW`/`OLD`.
    Trigger,
}

/// One declared function parameter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParamDef {
    /// Name the body uses to reference the parameter.
    pub name: String,
    /// Type OID of the parameter.
    pub type_oid: u32,
    /// Whether the parameter is `IN`, `OUT` or `INOUT`.
    pub mode: ParamMode,
    /// Default value expression, as SQL text.
    pub default: Option<String>,
}

impl ParamDef {
    /// Creates an `IN` parameter definition.
    #[must_use]
    pub fn new(name: impl Into<String>, type_oid: u32) -> Self {
        Self {
            name: name.into(),
            type_oid,
            mode: ParamMode::In,
            default: None,
        }
    }

    /// Creates an `OUT` parameter definition.
    #[must_use]
    pub fn out(name: impl Into<String>, type_oid: u32) -> Self {
        Self {
            name: name.into(),
            type_oid,
            mode: ParamMode::Out,
            default: None,
        }
    }

    /// Creates an `INOUT` parameter definition.
    #[must_use]
    pub fn inout(name: impl Into<String>, type_oid: u32) -> Self {
        Self {
            name: name.into(),
            type_oid,
            mode: ParamMode::InOut,
            default: None,
        }
    }

    /// Sets the parameter mode.
    #[must_use]
    pub fn with_mode(mut self, mode: ParamMode) -> Self {
        self.mode = mode;
        self
    }

    /// Sets the default value expression, as SQL text.
    #[must_use]
    pub fn with_default(mut self, default: impl Into<String>) -> Self {
        self.default = Some(default.into());
        self
    }
}

/// Severity of a message emitted with `RAISE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeLevel {
    /// `DEBUG`.
    Debug,
    /// `LOG`.
    Log,
    /// `INFO`.
    Info,
    /// `NOTICE`.
    Notice,
    /// `WARNING`.
    Warning,
}

impl NoticeLevel {
    /// Returns the PostgreSQL severity name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Log => "LOG",
            Self::Info => "INFO",
            Self::Notice => "NOTICE",
            Self::Warning => "WARNING",
        }
    }
}

/// A non-error message emitted by `RAISE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    /// Severity.
    pub level: NoticeLevel,
    /// Formatted message.
    pub message: String,
    /// Optional detail.
    pub detail: Option<String>,
    /// Optional hint.
    pub hint: Option<String>,
}

/// The outcome of a successful call.
#[derive(Clone, Debug, PartialEq)]
pub struct CallResult {
    /// The value passed to `RETURN`, or `NULL`.
    pub value: Datum,
    /// Rows produced by `RETURN NEXT` and `RETURN QUERY`.
    pub rows: Vec<Vec<Datum>>,
    /// Messages raised with `RAISE NOTICE` and friends.
    pub notices: Vec<Notice>,
}

impl Default for CallResult {
    fn default() -> Self {
        Self {
            value: Datum::Null,
            rows: Vec::new(),
            notices: Vec::new(),
        }
    }
}

/// The outcome of a trigger-function call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TriggerResult {
    /// The row returned by `RETURN NEW`/`RETURN OLD`, or `None` for
    /// `RETURN NULL`.
    pub row: Option<Vec<(String, Datum)>>,
    /// Messages raised during execution.
    pub notices: Vec<Notice>,
}

/// A compiled PL/pgSQL function body.
///
/// Compile once with [`PlpgsqlFunction::compile`] (or
/// [`PlpgsqlFunction::compile_with_params`] for named parameters), then call it
/// any number of times with [`PlpgsqlFunction::call`] and a [`Spi`]
/// implementation such as [`crate::MemorySpi`].
#[derive(Clone, Debug)]
pub struct PlpgsqlFunction {
    program: Block,
    params: Vec<ParamDef>,
    return_type: u32,
    max_depth: usize,
    max_iterations: u64,
    statement_timeout: Option<Duration>,
    source: String,
    name: Option<String>,
    kind: RoutineKind,
    routine_oid: u32,
    event_trigger: Option<(String, String)>,
}

impl PlpgsqlFunction {
    /// Compiles a function body.
    ///
    /// Parameters are named `arg1`, `arg2`, ... in declaration order; use
    /// [`PlpgsqlFunction::compile_with_params`] to choose the names.
    ///
    /// # Errors
    ///
    /// Returns a [`PlpgsqlError`] with SQLSTATE `42601` when the body cannot be
    /// parsed.
    pub fn compile(source: &str, param_types: &[u32], return_type: u32) -> Result<Self> {
        let params: Vec<ParamDef> = param_types
            .iter()
            .enumerate()
            .map(|(index, oid)| ParamDef::new(format!("arg{}", index + 1), *oid))
            .collect();
        Self::compile_with_params(source, &params, return_type)
    }

    /// Compiles a function body with named parameters.
    ///
    /// # Errors
    ///
    /// Returns a [`PlpgsqlError`] with SQLSTATE `42601` when the body cannot be
    /// parsed.
    pub fn compile_with_params(
        source: &str,
        params: &[ParamDef],
        return_type: u32,
    ) -> Result<Self> {
        let program = parse_program(source)?;
        check_constant_assignments(&program)?;
        Ok(Self {
            program,
            params: params.to_vec(),
            return_type,
            max_depth: DEFAULT_MAX_DEPTH,
            max_iterations: DEFAULT_MAX_ITERATIONS,
            statement_timeout: None,
            source: source.to_owned(),
            name: None,
            kind: RoutineKind::Function,
            routine_oid: 0,
            event_trigger: None,
        })
    }

    /// Compiles a procedure body.
    ///
    /// # Errors
    ///
    /// Returns a [`PlpgsqlError`] with SQLSTATE `42601` when the body cannot be
    /// parsed.
    pub fn compile_procedure(source: &str, params: &[ParamDef]) -> Result<Self> {
        Ok(Self::compile_with_params(source, params, 0)?.with_kind(RoutineKind::Procedure))
    }

    /// Sets whether the body is a function or a procedure.
    #[must_use]
    pub fn with_kind(mut self, kind: RoutineKind) -> Self {
        self.kind = kind;
        self
    }

    /// Returns whether the body is a function or a procedure.
    #[must_use]
    pub fn kind(&self) -> RoutineKind {
        self.kind
    }

    /// Sets the recursion limit.
    #[must_use]
    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }

    /// Sets the name used in error context entries.
    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Sets the routine OID reported by `GET DIAGNOSTICS ... PG_ROUTINE_OID`.
    #[must_use]
    pub fn with_routine_oid(mut self, oid: u32) -> Self {
        self.routine_oid = oid;
        self
    }

    /// Sets the `TG_EVENT` and `TG_TAG` variables visible to an event trigger
    /// function body.
    #[must_use]
    pub fn with_event_trigger_context(
        mut self,
        event: impl Into<String>,
        tag: impl Into<String>,
    ) -> Self {
        self.event_trigger = Some((event.into(), tag.into()));
        self
    }

    /// Runs the static analysis pass over the compiled body.
    ///
    /// Diagnostics are reported with their byte positions in the original
    /// source. Nested PL/pgSQL calls are not resolved, so unknown function
    /// names are reported as errors; use
    /// [`PlpgsqlFunction::analyze_with_resolver`] to let a resolver answer for
    /// them.
    #[must_use]
    pub fn analyze(&self) -> PlpgsqlAnalysis {
        crate::analysis::analyze(
            &self.program,
            &self.params,
            self.return_type,
            &self.source,
            None,
        )
    }

    /// Runs the static analysis pass with a resolver for nested calls.
    #[must_use]
    pub fn analyze_with_resolver(&self, resolver: &dyn FunctionResolver) -> PlpgsqlAnalysis {
        crate::analysis::analyze(
            &self.program,
            &self.params,
            self.return_type,
            &self.source,
            Some(resolver),
        )
    }

    /// Sets the iteration limit applied to each loop.
    #[must_use]
    pub fn with_max_iterations(mut self, max_iterations: u64) -> Self {
        self.max_iterations = max_iterations;
        self
    }

    /// Sets a statement timeout checked between statements and loop
    /// iterations.
    #[must_use]
    pub fn with_statement_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.statement_timeout = timeout;
        self
    }

    /// Returns the declared return type OID.
    #[must_use]
    pub fn return_type(&self) -> u32 {
        self.return_type
    }

    /// Returns the declared parameters.
    #[must_use]
    pub fn params(&self) -> &[ParamDef] {
        &self.params
    }

    /// Runs the function with `args` bound to the declared parameters.
    ///
    /// # Errors
    ///
    /// Returns the SQLSTATE-carrying [`PlpgsqlError`] raised by the body, the
    /// SPI layer, or a limit check.
    pub fn call(&mut self, args: &[Datum], spi: &mut impl Spi) -> Result<CallResult> {
        let mut resolver = NoopResolver;
        self.call_with_resolver(args, spi, &mut resolver)
    }

    /// Runs the function with a resolver for nested PL/pgSQL calls.
    ///
    /// # Errors
    ///
    /// Returns the SQLSTATE-carrying [`PlpgsqlError`] raised by the body, the
    /// SPI layer, a resolved callee, or a limit check.
    pub fn call_with_resolver(
        &mut self,
        args: &[Datum],
        spi: &mut impl Spi,
        resolver: &mut dyn FunctionResolver,
    ) -> Result<CallResult> {
        self.call_with_resolver_dyn(args, spi, resolver)
    }

    /// Runs the function with a resolver, accepting a trait-object SPI.
    ///
    /// This is the form a [`FunctionResolver`] uses to re-enter another
    /// compiled function: its `spi` argument is already a `&mut dyn Spi`.
    ///
    /// # Errors
    ///
    /// Returns the SQLSTATE-carrying [`PlpgsqlError`] raised by the body, the
    /// SPI layer, a resolved callee, or a limit check.
    pub fn call_with_resolver_dyn(
        &mut self,
        args: &[Datum],
        spi: &mut dyn Spi,
        resolver: &mut dyn FunctionResolver,
    ) -> Result<CallResult> {
        let _guard = DepthGuard::enter(self.max_depth)?;
        let input_count = self
            .params
            .iter()
            .filter(|param| param.mode.is_input())
            .count();
        if args.len() > input_count {
            return Err(argument_count_error(input_count, args.len()));
        }
        let input_names: Vec<String> = self
            .params
            .iter()
            .filter(|param| param.mode.is_input())
            .map(|param| param.name.clone())
            .collect();
        let mut runtime = Runtime::new(
            spi,
            input_names,
            self.max_iterations,
            self.statement_timeout,
            resolver,
            &self.source,
            self.kind,
        );
        runtime.routine_oid = self.routine_oid;
        runtime.frames.push(Frame::new());
        if let Some((event, tag)) = &self.event_trigger {
            let frame = &mut runtime.frames[0];
            let text = |value: &str| {
                VarSlot::new(PlValue::Scalar(Datum::Text(value.to_owned())), OID_TEXT)
            };
            frame.declare("tg_event".to_owned(), text(event));
            frame.declare("tg_tag".to_owned(), text(tag));
        }
        let mut input_index = 0;
        for def in &self.params {
            let (value, type_oid) = if def.mode.is_input() {
                match args.get(input_index) {
                    Some(arg) => {
                        input_index += 1;
                        let type_oid = resolve_polymorphic(def.type_oid, arg);
                        let value = if def.type_oid == crate::OID_ANYARRAY {
                            arg.clone()
                        } else {
                            coerce(arg, type_oid)?
                        };
                        (value, type_oid)
                    }
                    None => match &def.default {
                        Some(default) => {
                            let expr = crate::parser::parse_expression(default)?;
                            let value = eval(&expr, &mut runtime)?;
                            let type_oid = resolve_polymorphic(def.type_oid, &value);
                            let value = if def.type_oid == crate::OID_ANYARRAY {
                                value
                            } else {
                                coerce(&value, type_oid)?
                            };
                            (value, type_oid)
                        }
                        None => {
                            return Err(argument_count_error(input_count, args.len()));
                        }
                    },
                }
            } else {
                (Datum::Null, OID_INVALID)
            };
            runtime.frames[0].declare(
                def.name.clone(),
                VarSlot::new(PlValue::Scalar(value), type_oid),
            );
        }
        let control = match runtime.exec_block(&self.program) {
            Ok(control) => control,
            Err(error) => return Err(self.annotate(error)),
        };
        match control {
            Control::Normal | Control::Return => {}
            Control::Exit(label) => return Err(exit_outside_loop("EXIT", &label)),
            Control::Continue(label) => return Err(exit_outside_loop("CONTINUE", &label)),
        }
        let out_values = self.out_values(&runtime);
        let return_type = resolve_return_type(self.return_type, &runtime, &self.params);
        let mut rows = runtime.rows;
        let value = if self.kind == RoutineKind::Procedure {
            if !out_values.is_empty() {
                rows.push(out_values);
            }
            Datum::Null
        } else if out_values.is_empty() {
            let value = runtime
                .return_value
                .take()
                .map(|value| value.as_datum())
                .unwrap_or(Datum::Null);
            coerce(&value, return_type)?
        } else if out_values.len() == 1 {
            out_values[0].clone()
        } else {
            Datum::Array(out_values)
        };
        Ok(CallResult {
            value,
            rows,
            notices: runtime.notices,
        })
    }

    /// Compiles a trigger function body.
    ///
    /// # Errors
    ///
    /// Returns a [`PlpgsqlError`] with SQLSTATE `42601` when the body cannot be
    /// parsed.
    pub fn compile_trigger(source: &str) -> Result<Self> {
        Ok(Self::compile(source, &[], 0)?.with_kind(RoutineKind::Trigger))
    }

    /// Runs a trigger function with the given `TG_*`, `NEW` and `OLD`
    /// context.
    ///
    /// # Errors
    ///
    /// Returns the SQLSTATE-carrying [`PlpgsqlError`] raised by the body.
    pub fn call_trigger(
        &mut self,
        context: &TriggerContext,
        spi: &mut impl Spi,
    ) -> Result<TriggerResult> {
        let mut resolver = NoopResolver;
        self.call_trigger_with_resolver(context, spi, &mut resolver)
    }

    /// Runs a trigger function with a resolver for nested calls.
    ///
    /// # Errors
    ///
    /// Returns the SQLSTATE-carrying [`PlpgsqlError`] raised by the body.
    pub fn call_trigger_with_resolver(
        &mut self,
        context: &TriggerContext,
        spi: &mut impl Spi,
        resolver: &mut dyn FunctionResolver,
    ) -> Result<TriggerResult> {
        self.call_trigger_with_resolver_dyn(context, spi, resolver)
    }

    /// Runs a trigger function with a resolver and a trait-object SPI.
    ///
    /// # Errors
    ///
    /// Returns the SQLSTATE-carrying [`PlpgsqlError`] raised by the body.
    pub fn call_trigger_with_resolver_dyn(
        &mut self,
        context: &TriggerContext,
        spi: &mut dyn Spi,
        resolver: &mut dyn FunctionResolver,
    ) -> Result<TriggerResult> {
        let _guard = DepthGuard::enter(self.max_depth)?;
        let mut runtime = Runtime::new(
            spi,
            Vec::new(),
            self.max_iterations,
            self.statement_timeout,
            resolver,
            &self.source,
            RoutineKind::Trigger,
        );
        runtime.routine_oid = self.routine_oid;
        runtime.frames.push(Frame::new());
        install_trigger_variables(&mut runtime, context);
        let control = match runtime.exec_block(&self.program) {
            Ok(control) => control,
            Err(error) => return Err(self.annotate(error)),
        };
        match control {
            Control::Normal | Control::Return => {}
            Control::Exit(label) => return Err(exit_outside_loop("EXIT", &label)),
            Control::Continue(label) => return Err(exit_outside_loop("CONTINUE", &label)),
        }
        let row = match runtime.return_value.take() {
            Some(PlValue::Row(row)) => Some(row.fields),
            Some(PlValue::Scalar(Datum::Null)) | None => None,
            Some(PlValue::Scalar(other)) => {
                if other.is_null() {
                    None
                } else {
                    return Err(PlpgsqlError::new(
                        sqlstate::DATATYPE_MISMATCH,
                        "trigger function must return a record or NULL",
                    ));
                }
            }
        };
        Ok(TriggerResult {
            row,
            notices: runtime.notices,
        })
    }

    /// Collects the final values of `OUT` and `INOUT` parameters.
    fn out_values(&self, runtime: &Runtime<'_>) -> Vec<Datum> {
        let frame = runtime.frames.first();
        self.params
            .iter()
            .filter(|param| param.mode.is_output())
            .map(|param| {
                frame
                    .and_then(|frame| frame.vars.get(&param.name))
                    .map(|slot| slot.value.as_datum())
                    .unwrap_or(Datum::Null)
            })
            .collect()
    }

    /// Adds a `PL/pgSQL function ... line ...` context entry once per error.
    fn annotate(&self, mut error: PlpgsqlError) -> PlpgsqlError {
        if error
            .context
            .iter()
            .any(|entry| entry.starts_with("PL/pgSQL function "))
        {
            return error;
        }
        let line = error
            .position
            .map(|position| self.line_of(position))
            .unwrap_or(1);
        let name = self.name.as_deref().unwrap_or("anonymous");
        error.push_context(format!("PL/pgSQL function {name} line {line}"));
        error
    }

    /// Returns the 1-based line containing a byte position.
    fn line_of(&self, position: usize) -> usize {
        self.source
            .get(..position.min(self.source.len()))
            .map(|prefix| prefix.matches('\n').count() + 1)
            .unwrap_or(1)
    }
}

/// Resolver used by [`PlpgsqlFunction::call`]: it never resolves a function.
struct NoopResolver;

impl FunctionResolver for NoopResolver {
    fn resolve(&self, _name: &str, _arg_types: &[u32]) -> Option<FunctionSignature> {
        None
    }

    fn call(
        &mut self,
        signature: FunctionSignature,
        _args: &[Datum],
        _spi: &mut dyn Spi,
    ) -> Result<CallResult> {
        Err(PlpgsqlError::new(
            sqlstate::UNDEFINED_FUNCTION,
            format!("function {} does not exist", signature.name),
        ))
    }
}

/// Program flow produced by a statement.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Control {
    Normal,
    Return,
    Exit(Option<String>),
    Continue(Option<String>),
}

/// One block's variable namespace.
struct Frame {
    vars: HashMap<String, VarSlot>,
}

impl Frame {
    fn new() -> Self {
        Self {
            vars: HashMap::new(),
        }
    }

    fn declare(&mut self, name: String, slot: VarSlot) {
        self.vars.insert(name, slot);
    }
}

/// One variable binding.
struct VarSlot {
    value: PlValue,
    initial: PlValue,
    type_oid: u32,
    not_null: bool,
    constant: bool,
    alias: Option<AliasTarget>,
}

impl VarSlot {
    fn new(value: PlValue, type_oid: u32) -> Self {
        Self {
            initial: value.clone(),
            value,
            type_oid,
            not_null: false,
            constant: false,
            alias: None,
        }
    }
}

/// Diagnostics readable with `GET DIAGNOSTICS`.
#[derive(Clone, Debug, Default)]
struct Diagnostics {
    row_count: u64,
    sqlstate: Option<String>,
    message_text: Option<String>,
    detail: Option<String>,
    hint: Option<String>,
    context: Option<String>,
    column_name: Option<String>,
    constraint_name: Option<String>,
    table_name: Option<String>,
    schema_name: Option<String>,
    datatype_name: Option<String>,
}

/// An open cursor.
struct Portal {
    rows: Vec<Vec<Datum>>,
    columns: Vec<String>,
    position: usize,
    scroll: bool,
}

/// Execution state for one call.
struct Runtime<'a> {
    spi: &'a mut dyn Spi,
    resolver: &'a mut dyn FunctionResolver,
    registry: Registry,
    frames: Vec<Frame>,
    labels: Vec<(String, usize)>,
    param_names: Vec<String>,
    cursors: HashMap<String, Portal>,
    bound_cursors: HashMap<String, BoundCursor>,
    source: &'a str,
    kind: RoutineKind,
    routine_oid: u32,
    rows: Vec<Vec<Datum>>,
    return_value: Option<PlValue>,
    notices: Vec<Notice>,
    found: bool,
    diagnostics: Diagnostics,
    current_error: Option<PlpgsqlError>,
    handler_active: bool,
    max_iterations: u64,
    deadline: Option<Instant>,
}

/// A cursor declared with parameters.
#[derive(Clone)]
struct BoundCursor {
    params: Vec<CursorParam>,
    query: Query,
    scroll: Option<bool>,
}

impl<'a> Runtime<'a> {
    fn new(
        spi: &'a mut dyn Spi,
        param_names: Vec<String>,
        max_iterations: u64,
        timeout: Option<Duration>,
        resolver: &'a mut dyn FunctionResolver,
        source: &'a str,
        kind: RoutineKind,
    ) -> Self {
        Self {
            spi,
            resolver,
            registry: Registry::bootstrap(),
            frames: Vec::new(),
            labels: Vec::new(),
            param_names,
            cursors: HashMap::new(),
            bound_cursors: HashMap::new(),
            source,
            kind,
            routine_oid: 0,
            rows: Vec::new(),
            return_value: None,
            notices: Vec::new(),
            found: false,
            diagnostics: Diagnostics::default(),
            current_error: None,
            handler_active: false,
            max_iterations,
            deadline: timeout.map(|timeout| Instant::now() + timeout),
        }
    }

    // -- variables ---------------------------------------------------------

    fn find_slot(&self, name: &str) -> Option<&VarSlot> {
        for frame in self.frames.iter().rev() {
            if let Some(slot) = frame.vars.get(name) {
                return Some(slot);
            }
        }
        None
    }

    fn find_slot_mut(&mut self, name: &str) -> Option<&mut VarSlot> {
        for frame in self.frames.iter_mut().rev() {
            if frame.vars.contains_key(name) {
                return frame.vars.get_mut(name);
            }
        }
        None
    }

    fn resolve_var(&self, name: &str) -> Option<PlValue> {
        self.resolve_var_depth(name, 0)
    }

    fn resolve_var_depth(&self, name: &str, depth: usize) -> Option<PlValue> {
        if depth > 16 {
            return None;
        }
        let slot = self.find_slot(name)?;
        match &slot.alias {
            None => Some(slot.value.clone()),
            Some(AliasTarget::Param(index)) => {
                let target = self.param_names.get(index.saturating_sub(1) as usize)?;
                self.resolve_var_depth(target, depth + 1)
            }
            Some(AliasTarget::Variable(target)) => self.resolve_var_depth(target, depth + 1),
        }
    }

    fn alias_slot_name(&self, name: &str, depth: usize) -> Option<String> {
        if depth > 16 {
            return None;
        }
        let slot = self.find_slot(name)?;
        match &slot.alias {
            None => Some(name.to_owned()),
            Some(AliasTarget::Param(index)) => self
                .param_names
                .get(index.saturating_sub(1) as usize)
                .cloned(),
            Some(AliasTarget::Variable(target)) => self.alias_slot_name(target, depth + 1),
        }
    }

    fn lookup_datum(&self, parts: &[String]) -> Option<Datum> {
        match parts {
            [name] => {
                if let Some(value) = self.resolve_var(name) {
                    return Some(value_for_expr(&value));
                }
                match name.as_str() {
                    "found" => Some(Datum::Bool(self.found)),
                    "sqlstate" if self.handler_active => Some(Datum::Text(
                        self.current_error
                            .as_ref()
                            .map(|error| error.sqlstate.clone())
                            .unwrap_or_default(),
                    )),
                    "sqlerrm" if self.handler_active => Some(Datum::Text(
                        self.current_error
                            .as_ref()
                            .map(|error| error.message.clone())
                            .unwrap_or_default(),
                    )),
                    _ => None,
                }
            }
            [qualifier, name] => {
                if let Some(frame_index) = self
                    .labels
                    .iter()
                    .rev()
                    .find(|(label, _)| label == qualifier)
                    .map(|(_, index)| *index)
                {
                    return self
                        .frames
                        .get(frame_index)?
                        .vars
                        .get(name)
                        .map(|slot| value_for_expr(&slot.value));
                }
                match self.resolve_var(qualifier)? {
                    PlValue::Row(row) => row.get(name).cloned(),
                    PlValue::Scalar(_) => None,
                }
            }
            [qualifier, base, field] => {
                let frame_index = self
                    .labels
                    .iter()
                    .rev()
                    .find(|(label, _)| label == qualifier)
                    .map(|(_, index)| *index)?;
                match &self.frames.get(frame_index)?.vars.get(base)?.value {
                    PlValue::Row(row) => row.get(field).cloned(),
                    PlValue::Scalar(_) => None,
                }
            }
            _ => None,
        }
    }

    fn assign(&mut self, target: &Target, value: PlValue) -> Result<()> {
        match target {
            Target::Var(name) => {
                let slot_name = self.alias_slot_name(name, 0);
                let slot_name = match slot_name {
                    Some(slot_name) => slot_name,
                    None => return self.assign_special(name, value),
                };
                let slot = self
                    .find_slot_mut(&slot_name)
                    .ok_or_else(|| undefined_variable(name))?;
                if slot.constant {
                    return Err(PlpgsqlError::new(
                        sqlstate::ASSIGNMENT_ERROR,
                        format!("variable \"{name}\" is declared CONSTANT"),
                    ));
                }
                let coerced = match value {
                    PlValue::Row(row) => PlValue::Row(row),
                    PlValue::Scalar(datum) => {
                        if matches!(slot.value, PlValue::Row(_)) {
                            match datum {
                                Datum::Array(items) => {
                                    let mut row = Row::default();
                                    for (index, item) in items.into_iter().enumerate() {
                                        row.set(&format!("f{}", index + 1), item);
                                    }
                                    PlValue::Row(row)
                                }
                                Datum::Null => PlValue::Scalar(Datum::Null),
                                other => {
                                    let mut row = Row::default();
                                    row.set("f1", other);
                                    PlValue::Row(row)
                                }
                            }
                        } else {
                            PlValue::Scalar(coerce(&datum, slot.type_oid)?)
                        }
                    }
                };
                if slot.not_null && coerced.is_null() {
                    return Err(PlpgsqlError::new(
                        sqlstate::NULL_VALUE_NOT_ALLOWED,
                        format!(
                            "null value cannot be assigned to variable \"{name}\" declared NOT NULL"
                        ),
                    ));
                }
                slot.value = coerced;
                Ok(())
            }
            Target::Field(base, field) => {
                let slot = self
                    .find_slot_mut(base)
                    .ok_or_else(|| undefined_variable(base))?;
                match &mut slot.value {
                    PlValue::Row(row) => {
                        if row.get(field).is_none() {
                            return Err(PlpgsqlError::new(
                                sqlstate::UNDEFINED_COLUMN,
                                format!("record \"{base}\" has no field \"{field}\""),
                            ));
                        }
                        row.set(field, value.as_datum());
                        Ok(())
                    }
                    PlValue::Scalar(_) => Err(PlpgsqlError::new(
                        sqlstate::SYNTAX_ERROR,
                        format!("\"{base}.{field}\" is not a known variable"),
                    )),
                }
            }
        }
    }

    /// Assigns to the special variables `FOUND`, `SQLSTATE` and `SQLERRM`.
    fn assign_special(&mut self, name: &str, value: PlValue) -> Result<()> {
        match name {
            "found" => {
                self.found = as_bool_or_false(&value.as_datum())?;
                Ok(())
            }
            "sqlstate" | "sqlerrm" if self.handler_active => Err(PlpgsqlError::new(
                sqlstate::ASSIGNMENT_ERROR,
                format!("variable \"{name}\" is declared CONSTANT"),
            )),
            _ => Err(undefined_variable(name)),
        }
    }

    fn eval_plvalue(&mut self, expr: &rusty_sql::ast::Expr) -> Result<PlValue> {
        if let ExprKind::ColumnRef(reference) = &expr.kind {
            if reference.parts.len() == 1 {
                if let Some(value) = self.resolve_var(&reference.parts[0].value) {
                    if matches!(value, PlValue::Row(_)) {
                        return Ok(value);
                    }
                }
            }
        }
        Ok(PlValue::Scalar(eval(expr, self)?))
    }

    // -- blocks ------------------------------------------------------------

    fn exec_block(&mut self, block: &Block) -> Result<Control> {
        self.check_deadline()?;
        let savepoint = self.spi.savepoint();
        let frame_index = self.frames.len();
        self.frames.push(Frame::new());
        if let Some(label) = &block.label {
            self.labels.push((label.clone(), frame_index));
        }
        let declared = self.declare_all(block, frame_index);
        let outcome = match declared {
            Ok(()) => self.exec_stmts(&block.body),
            Err(error) => Err(error),
        };
        match outcome {
            Ok(control) => {
                self.pop_block_label(block);
                self.frames.truncate(frame_index);
                self.spi.release(savepoint);
                if let Control::Exit(Some(label)) = &control {
                    if block.label.as_deref() == Some(label.as_str()) {
                        return Ok(Control::Normal);
                    }
                }
                Ok(control)
            }
            Err(error) => {
                self.spi.rollback_to(savepoint);
                if block.handlers.is_empty() {
                    self.spi.release(savepoint);
                    self.pop_block_label(block);
                    self.frames.truncate(frame_index);
                    return Err(error);
                }
                self.reset_frame(frame_index);
                let handler = block
                    .handlers
                    .iter()
                    .find(|handler| handler_matches(handler, &error.sqlstate))
                    .cloned();
                let Some(handler) = handler else {
                    self.spi.release(savepoint);
                    self.pop_block_label(block);
                    self.frames.truncate(frame_index);
                    return Err(error);
                };
                self.record_error(&error);
                self.install_exception_vars(frame_index, &error);
                let previous = self.current_error.replace(error);
                self.handler_active = true;
                let outcome = self.exec_stmts(&handler.body);
                self.handler_active = false;
                self.current_error = previous;
                self.pop_block_label(block);
                self.frames.truncate(frame_index);
                match outcome {
                    Ok(control) => {
                        self.spi.release(savepoint);
                        Ok(control)
                    }
                    Err(error) => {
                        self.spi.release(savepoint);
                        Err(error)
                    }
                }
            }
        }
    }

    fn pop_block_label(&mut self, block: &Block) {
        if block.label.is_some() {
            self.labels.pop();
        }
    }

    fn declare_all(&mut self, block: &Block, frame_index: usize) -> Result<()> {
        for declaration in &block.declarations {
            let (type_oid, initial) = match &declaration.kind {
                DeclType::Named(name) => {
                    let oid = type_oid_for_name(name);
                    if is_array_type(name) || is_polymorphic(oid) {
                        (OID_INVALID, PlValue::Scalar(Datum::Null))
                    } else {
                        (oid, PlValue::Scalar(Datum::Null))
                    }
                }
                DeclType::TypeOf { relation, column } => {
                    let (columns, types) = self.relation_columns(relation)?;
                    let index = columns.iter().position(|name| name == column).or_else(|| {
                        columns
                            .iter()
                            .position(|name| name.eq_ignore_ascii_case(column))
                    });
                    let Some(index) = index else {
                        return Err(PlpgsqlError::new(
                            sqlstate::UNDEFINED_COLUMN,
                            format!(
                                "column \"{column}\" of relation \"{relation}\" does not exist"
                            ),
                        ));
                    };
                    let oid = types.get(index).copied().unwrap_or(OID_INVALID);
                    let oid = if oid == OID_INVALID { OID_TEXT } else { oid };
                    (oid, PlValue::Scalar(Datum::Null))
                }
                DeclType::RowType { relation } => {
                    let (columns, _) = self.relation_columns(relation)?;
                    let mut row = Row::default();
                    for name in columns {
                        row.set(&name, Datum::Null);
                    }
                    (OID_INVALID, PlValue::Row(row))
                }
                DeclType::Record => (OID_INVALID, PlValue::Row(Row::default())),
                DeclType::RefCursor => (OID_TEXT, PlValue::Scalar(Datum::Null)),
                DeclType::Cursor {
                    params,
                    query,
                    scroll,
                } => {
                    self.bound_cursors.insert(
                        declaration.name.clone(),
                        BoundCursor {
                            params: params.clone(),
                            query: query.clone(),
                            scroll: *scroll,
                        },
                    );
                    (
                        OID_TEXT,
                        PlValue::Scalar(Datum::Text(declaration.name.clone())),
                    )
                }
            };
            let value = match &declaration.default {
                Some(expr) => {
                    let value = self.eval_plvalue(expr)?;
                    match value {
                        PlValue::Row(row) => PlValue::Row(row),
                        PlValue::Scalar(datum) => PlValue::Scalar(coerce(&datum, type_oid)?),
                    }
                }
                None => initial,
            };
            let mut slot = VarSlot::new(value, type_oid);
            slot.not_null = declaration.not_null;
            slot.constant = declaration.constant;
            slot.alias = declaration.alias.clone();
            slot.initial = slot.value.clone();
            self.frames[frame_index].declare(declaration.name.clone(), slot);
        }
        Ok(())
    }

    /// Returns the column names and type OIDs of a relation.
    fn relation_columns(&mut self, relation: &str) -> Result<(Vec<String>, Vec<u32>)> {
        let sql = format!("SELECT * FROM {relation} WHERE false");
        let result = self.run_sql(&sql, &[])?;
        Ok((result.columns, result.column_types))
    }

    fn reset_frame(&mut self, frame_index: usize) {
        if let Some(frame) = self.frames.get_mut(frame_index) {
            for slot in frame.vars.values_mut() {
                slot.value = slot.initial.clone();
            }
        }
    }

    fn install_exception_vars(&mut self, frame_index: usize, error: &PlpgsqlError) {
        let entries = [
            ("sqlstate", Some(error.sqlstate.clone())),
            ("sqlerrm", Some(error.message.clone())),
            (
                "pg_exception_detail",
                error.detail.as_ref().map(|detail| detail.to_string()),
            ),
            (
                "pg_exception_hint",
                error.hint.as_ref().map(|hint| hint.to_string()),
            ),
            ("pg_exception_context", Some(error.context.join("\n"))),
        ];
        for (name, value) in entries {
            let slot = VarSlot::new(
                PlValue::Scalar(Datum::Text(value.unwrap_or_default())),
                OID_TEXT,
            );
            self.frames[frame_index].declare(name.to_owned(), slot);
        }
    }

    fn record_error(&mut self, error: &PlpgsqlError) {
        self.diagnostics.sqlstate = Some(error.sqlstate.clone());
        self.diagnostics.message_text = Some(error.message.clone());
        self.diagnostics.detail = error.detail.as_ref().map(|detail| detail.to_string());
        self.diagnostics.hint = error.hint.as_ref().map(|hint| hint.to_string());
        self.diagnostics.context = Some(error.context.join("\n"));
        if let Some(fields) = &error.fields {
            self.diagnostics.column_name = fields.column_name.clone();
            self.diagnostics.constraint_name = fields.constraint_name.clone();
            self.diagnostics.table_name = fields.table_name.clone();
            self.diagnostics.schema_name = fields.schema_name.clone();
            self.diagnostics.datatype_name = fields.datatype_name.clone();
        }
    }

    // -- statements --------------------------------------------------------

    fn exec_stmts(&mut self, statements: &[Stmt]) -> Result<Control> {
        for statement in statements {
            self.check_deadline()?;
            match self.exec_stmt(statement) {
                Ok(Control::Normal) => {}
                Ok(control) => return Ok(control),
                Err(mut error) => {
                    let span = statement_span(statement);
                    if error.position.is_none() {
                        error.position = Some(span.start);
                    }
                    error.push_context(format!("PL/pgSQL statement at byte {}", span.start));
                    return Err(error);
                }
            }
        }
        Ok(Control::Normal)
    }

    fn exec_stmt(&mut self, statement: &Stmt) -> Result<Control> {
        match statement {
            Stmt::Assignment { target, value, .. } => {
                let value = self.eval_plvalue(value)?;
                self.assign(target, value)?;
                Ok(Control::Normal)
            }
            Stmt::Sql(sql) => self.exec_sql(sql),
            Stmt::Perform { sql, .. } => {
                let (text, params) = self.substitute(&format!("SELECT {sql}"))?;
                let result = self.run_sql(&text, &params)?;
                self.found = !result.rows.is_empty();
                self.diagnostics.row_count = result.row_count();
                Ok(Control::Normal)
            }
            Stmt::If {
                branches,
                else_body,
                ..
            } => {
                for (condition, body) in branches {
                    let value = eval(condition, self)?;
                    if as_bool_or_false(&value)? {
                        return self.exec_stmts(body);
                    }
                }
                match else_body {
                    Some(body) => self.exec_stmts(body),
                    None => Ok(Control::Normal),
                }
            }
            Stmt::Case {
                operand,
                whens,
                else_body,
                ..
            } => {
                let operand = match operand {
                    Some(operand) => Some(eval(operand, self)?),
                    None => None,
                };
                for (condition, body) in whens {
                    let condition = eval(condition, self)?;
                    let matched = match &operand {
                        Some(value) => {
                            if value.is_null() || condition.is_null() {
                                false
                            } else {
                                matches!(
                                    self.registry
                                        .call("eq", &[value.clone(), condition])
                                        .map_err(crate::types::func_error)?,
                                    Datum::Bool(true)
                                )
                            }
                        }
                        None => matches!(condition, Datum::Bool(true)),
                    };
                    if matched {
                        return self.exec_stmts(body);
                    }
                }
                match else_body {
                    Some(body) => self.exec_stmts(body),
                    None => Err(PlpgsqlError::new(
                        sqlstate::CASE_NOT_FOUND,
                        "case not found",
                    )),
                }
            }
            Stmt::Loop { label, body, .. } => self.exec_simple_loop(label, body),
            Stmt::While {
                label,
                condition,
                body,
                ..
            } => {
                let mut iterations = 0u64;
                loop {
                    self.check_deadline()?;
                    self.count_iteration(&mut iterations)?;
                    let value = eval(condition, self)?;
                    if !as_bool_or_false(&value)? {
                        break;
                    }
                    match self.exec_stmts(body)? {
                        Control::Normal => {}
                        Control::Continue(target) => {
                            if label_matches(&target, label) {
                                continue;
                            }
                            return Ok(Control::Continue(target));
                        }
                        Control::Exit(target) => {
                            if label_matches(&target, label) {
                                break;
                            }
                            return Ok(Control::Exit(target));
                        }
                        Control::Return => return Ok(Control::Return),
                    }
                }
                Ok(Control::Normal)
            }
            Stmt::ForRange {
                label,
                var,
                reverse,
                lower,
                upper,
                step,
                body,
                ..
            } => self.exec_for_range(label, var, *reverse, lower, upper, step.as_ref(), body),
            Stmt::ForQuery {
                label,
                var,
                query,
                body,
                ..
            } => self.exec_for_query(label, var, query, body),
            Stmt::ForEach {
                label,
                var,
                slice,
                array,
                body,
                ..
            } => self.exec_foreach(label, var, slice.as_ref(), array, body),
            Stmt::Exit { label, when, .. } => {
                if let Some(when) = when {
                    let value = eval(when, self)?;
                    if !as_bool_or_false(&value)? {
                        return Ok(Control::Normal);
                    }
                }
                Ok(Control::Exit(label.clone()))
            }
            Stmt::Continue { label, when, .. } => {
                if let Some(when) = when {
                    let value = eval(when, self)?;
                    if !as_bool_or_false(&value)? {
                        return Ok(Control::Normal);
                    }
                }
                Ok(Control::Continue(label.clone()))
            }
            Stmt::Return { value, .. } => {
                let value = match value {
                    Some(expr) => self.eval_plvalue(expr)?,
                    None => PlValue::null(),
                };
                self.return_value = Some(value);
                Ok(Control::Return)
            }
            Stmt::ReturnNext { value, .. } => {
                let value = match value {
                    Some(expr) => self.eval_plvalue(expr)?,
                    None => PlValue::null(),
                };
                self.rows.push(value_to_row(&value));
                Ok(Control::Normal)
            }
            Stmt::ReturnQuery { query, .. } => {
                let (_, result) = self.run_query(query)?;
                self.found = !result.rows.is_empty();
                self.diagnostics.row_count = result.row_count();
                self.rows.extend(result.rows);
                Ok(Control::Normal)
            }
            Stmt::Raise {
                level,
                message,
                args,
                options,
                ..
            } => self.exec_raise(*level, message.as_ref(), args, options),
            Stmt::Execute {
                sql,
                into,
                using,
                strict,
                ..
            } => {
                let sql_value = eval(sql, self)?;
                let sql_text = as_text_or_empty(&sql_value);
                let mut params = Vec::with_capacity(using.len());
                for expr in using {
                    params.push(eval(expr, self)?);
                }
                let result = self
                    .spi
                    .execute_dynamic(&sql_text, &params)
                    .map_err(PlpgsqlError::from)?;
                self.found = !result.rows.is_empty() || result.row_count() > 0;
                self.diagnostics.row_count = result.row_count();
                if let Some(into) = into {
                    self.assign_result(&into.targets, &result.rows, *strict, &result.columns)?;
                }
                Ok(Control::Normal)
            }
            Stmt::GetDiagnostics { items, stacked, .. } => {
                if *stacked {
                    if !self.handler_active {
                        return Err(PlpgsqlError::new(
                            sqlstate::STACKED_DIAGNOSTICS_ACCESSED_WITHOUT_ACTIVE_HANDLER,
                            "GET STACKED DIAGNOSTICS cannot be called outside an exception handler",
                        ));
                    }
                    let error = self.current_error.clone().ok_or_else(|| {
                        PlpgsqlError::new(
                            sqlstate::STACKED_DIAGNOSTICS_ACCESSED_WITHOUT_ACTIVE_HANDLER,
                            "GET STACKED DIAGNOSTICS cannot be called outside an exception handler",
                        )
                    })?;
                    for (target, item) in items {
                        let value = stacked_diagnostic_value(&error, *item);
                        self.assign(target, PlValue::Scalar(value))?;
                    }
                } else {
                    for (target, item) in items {
                        if !item.is_current() {
                            return Err(PlpgsqlError::new(
                                sqlstate::SYNTAX_ERROR,
                                format!(
                                    "diagnostics item {} is not allowed in GET CURRENT DIAGNOSTICS",
                                    item.name()
                                ),
                            ));
                        }
                        let value = self.diagnostic_value(*item);
                        self.assign(target, PlValue::Scalar(value))?;
                    }
                }
                Ok(Control::Normal)
            }
            Stmt::Open {
                cursor,
                scroll,
                query,
                args,
                ..
            } => self.exec_open(cursor, *scroll, query.as_ref(), args),
            Stmt::Fetch {
                cursor,
                direction,
                into,
                ..
            } => self.exec_fetch(cursor, direction, into.as_ref()),
            Stmt::Move {
                cursor, direction, ..
            } => self.exec_fetch(cursor, direction, None),
            Stmt::Close { cursor, .. } => {
                self.check_cursor_variable(cursor)?;
                let key = self.cursor_key(cursor);
                if self.cursors.remove(&key).is_none() {
                    return Err(cursor_not_found(&key));
                }
                Ok(Control::Normal)
            }
            Stmt::Null { .. } => Ok(Control::Normal),
            Stmt::Call { callee, .. } => self.exec_call(callee),
            Stmt::Assert {
                condition, message, ..
            } => self.exec_assert(condition, message.as_ref()),
            Stmt::Transaction { kind, .. } => {
                if self.kind != RoutineKind::Procedure {
                    return Err(PlpgsqlError::new(
                        sqlstate::INVALID_TRANSACTION_TERMINATION,
                        match kind {
                            TransactionKind::Commit => {
                                "cannot commit while a PL/pgSQL function is running"
                            }
                            TransactionKind::Rollback => {
                                "cannot roll back while a PL/pgSQL function is running"
                            }
                        },
                    ));
                }
                match kind {
                    TransactionKind::Commit => {
                        self.spi.commit().map_err(PlpgsqlError::from)?;
                    }
                    TransactionKind::Rollback => {
                        self.spi.rollback().map_err(PlpgsqlError::from)?;
                    }
                }
                Ok(Control::Normal)
            }
            Stmt::Block(block) => self.exec_block(block),
        }
    }

    fn exec_simple_loop(&mut self, label: &Option<String>, body: &[Stmt]) -> Result<Control> {
        let mut iterations = 0u64;
        loop {
            self.check_deadline()?;
            self.count_iteration(&mut iterations)?;
            match self.exec_stmts(body)? {
                Control::Normal => {}
                Control::Continue(target) => {
                    if label_matches(&target, label) {
                        continue;
                    }
                    return Ok(Control::Continue(target));
                }
                Control::Exit(target) => {
                    if label_matches(&target, label) {
                        break;
                    }
                    return Ok(Control::Exit(target));
                }
                Control::Return => return Ok(Control::Return),
            }
        }
        Ok(Control::Normal)
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_for_range(
        &mut self,
        label: &Option<String>,
        var: &str,
        reverse: bool,
        lower: &rusty_sql::ast::Expr,
        upper: &rusty_sql::ast::Expr,
        step: Option<&rusty_sql::ast::Expr>,
        body: &[Stmt],
    ) -> Result<Control> {
        self.ensure_loop_variable(var, PlValue::Scalar(Datum::Int4(0)), OID_INT4);
        let lower = as_i64(&eval(lower, self)?)?;
        let upper = as_i64(&eval(upper, self)?)?;
        let mut step = match step {
            Some(expr) => as_i64(&eval(expr, self)?)?,
            None => 1,
        };
        if step == 0 {
            return Err(PlpgsqlError::new(
                sqlstate::INVALID_PARAMETER_VALUE,
                "BY value of 0 is not allowed",
            ));
        }
        if reverse {
            step = -step;
        }
        let mut current = lower;
        let mut iterations = 0u64;
        while if step > 0 {
            current <= upper
        } else {
            current >= upper
        } {
            self.check_deadline()?;
            self.count_iteration(&mut iterations)?;
            self.assign(
                &Target::Var(var.to_owned()),
                PlValue::Scalar(Datum::Int8(current)),
            )?;
            match self.exec_stmts(body)? {
                Control::Normal => {}
                Control::Continue(target) => {
                    if !label_matches(&target, label) {
                        return Ok(Control::Continue(target));
                    }
                }
                Control::Exit(target) => {
                    if label_matches(&target, label) {
                        break;
                    }
                    return Ok(Control::Exit(target));
                }
                Control::Return => return Ok(Control::Return),
            }
            current = current.checked_add(step).ok_or_else(|| {
                PlpgsqlError::new(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "integer variable overflowed in FOR loop",
                )
            })?;
        }
        Ok(Control::Normal)
    }

    fn exec_for_query(
        &mut self,
        label: &Option<String>,
        var: &str,
        query: &Query,
        body: &[Stmt],
    ) -> Result<Control> {
        self.ensure_loop_variable(var, PlValue::Row(Row::default()), OID_INVALID);
        let (columns, result) = self.run_query(query)?;
        self.found = !result.rows.is_empty();
        self.diagnostics.row_count = result.row_count();
        let mut iterations = 0u64;
        for row in result.rows {
            self.check_deadline()?;
            self.count_iteration(&mut iterations)?;
            self.assign_row(&Target::Var(var.to_owned()), &columns, &row)?;
            match self.exec_stmts(body)? {
                Control::Normal => {}
                Control::Continue(target) => {
                    if label_matches(&target, label) {
                        continue;
                    }
                    return Ok(Control::Continue(target));
                }
                Control::Exit(target) => {
                    if label_matches(&target, label) {
                        break;
                    }
                    return Ok(Control::Exit(target));
                }
                Control::Return => return Ok(Control::Return),
            }
        }
        Ok(Control::Normal)
    }

    fn exec_foreach(
        &mut self,
        label: &Option<String>,
        var: &str,
        slice: Option<&rusty_sql::ast::Expr>,
        array: &rusty_sql::ast::Expr,
        body: &[Stmt],
    ) -> Result<Control> {
        self.ensure_loop_variable(var, PlValue::null(), OID_INVALID);
        let value = eval(array, self)?;
        let items = match value {
            Datum::Array(items) => match slice {
                Some(slice) => {
                    let dimensions = as_i64(&eval(slice, self)?)?;
                    if dimensions < 0 {
                        return Err(PlpgsqlError::new(
                            sqlstate::INVALID_PARAMETER_VALUE,
                            "SLICE value must not be negative",
                        ));
                    }
                    let mut slices = Vec::new();
                    collect_slices(
                        &Datum::Array(items),
                        usize::try_from(dimensions).unwrap_or(usize::MAX),
                        &mut slices,
                    );
                    slices
                }
                None => items,
            },
            Datum::Null => Vec::new(),
            other => {
                return Err(PlpgsqlError::new(
                    sqlstate::DATATYPE_MISMATCH,
                    format!(
                        "FOREACH expression must yield an array, not type {}",
                        other.type_name()
                    ),
                ));
            }
        };
        let mut iterations = 0u64;
        for item in items {
            self.check_deadline()?;
            self.count_iteration(&mut iterations)?;
            self.assign(&Target::Var(var.to_owned()), PlValue::Scalar(item))?;
            match self.exec_stmts(body)? {
                Control::Normal => {}
                Control::Continue(target) => {
                    if label_matches(&target, label) {
                        continue;
                    }
                    return Ok(Control::Continue(target));
                }
                Control::Exit(target) => {
                    if label_matches(&target, label) {
                        break;
                    }
                    return Ok(Control::Exit(target));
                }
                Control::Return => return Ok(Control::Return),
            }
        }
        Ok(Control::Normal)
    }

    fn exec_raise(
        &mut self,
        level: RaiseLevel,
        message: Option<&rusty_sql::ast::Expr>,
        args: &[rusty_sql::ast::Expr],
        options: &[crate::ast::RaiseOption],
    ) -> Result<Control> {
        let mut code: Option<String> = None;
        let mut message_text: Option<String> = None;
        let mut detail: Option<String> = None;
        let mut hint: Option<String> = None;
        let mut fields = crate::error::ErrorFields::default();
        if message.is_none() && options.is_empty() {
            if let Some(error) = &self.current_error {
                let mut error = error.clone();
                error.push_context("PL/pgSQL exception handler");
                return Err(error);
            }
            return Err(PlpgsqlError::new(
                sqlstate::STACKED_DIAGNOSTICS_ACCESSED_WITHOUT_ACTIVE_HANDLER,
                "RAISE without parameters cannot be used outside an exception handler",
            ));
        }
        let mut formatted = None;
        if let Some(message) = message {
            let value = eval(message, self)?;
            let text = as_text_or_empty(&value);
            let mut evaluated = Vec::with_capacity(args.len());
            for arg in args {
                evaluated.push(eval(arg, self)?);
            }
            formatted = Some(format_raise(&text, &evaluated)?);
        }
        for option in options {
            let value = eval(&option.value, self)?;
            let text = as_text_or_empty(&value);
            match option.kind {
                RaiseOptionKind::Errcode => {
                    code = Some(normalize_errcode(&text)?);
                }
                RaiseOptionKind::Message => message_text = Some(text),
                RaiseOptionKind::Detail => detail = Some(text),
                RaiseOptionKind::Hint => hint = Some(text),
                RaiseOptionKind::Column => fields.column_name = Some(text),
                RaiseOptionKind::Constraint => fields.constraint_name = Some(text),
                RaiseOptionKind::Table => fields.table_name = Some(text),
                RaiseOptionKind::Schema => fields.schema_name = Some(text),
                RaiseOptionKind::Datatype => fields.datatype_name = Some(text),
            }
        }
        let message = message_text
            .or(formatted)
            .or_else(|| code.clone())
            .unwrap_or_default();
        match level {
            RaiseLevel::Debug
            | RaiseLevel::Log
            | RaiseLevel::Info
            | RaiseLevel::Notice
            | RaiseLevel::Warning => {
                self.notices.push(Notice {
                    level: match level {
                        RaiseLevel::Debug => NoticeLevel::Debug,
                        RaiseLevel::Log => NoticeLevel::Log,
                        RaiseLevel::Info => NoticeLevel::Info,
                        RaiseLevel::Notice => NoticeLevel::Notice,
                        _ => NoticeLevel::Warning,
                    },
                    message,
                    detail,
                    hint,
                });
                Ok(Control::Normal)
            }
            RaiseLevel::Exception => {
                let mut error = PlpgsqlError::new(
                    code.unwrap_or_else(|| sqlstate::RAISE_EXCEPTION.to_owned()),
                    message,
                );
                error.detail = detail.map(String::into_boxed_str);
                error.hint = hint.map(String::into_boxed_str);
                if fields != crate::error::ErrorFields::default() {
                    error.fields = Some(Box::new(fields));
                }
                Err(error)
            }
        }
    }

    fn exec_open(
        &mut self,
        cursor: &str,
        scroll: Option<bool>,
        query: Option<&Query>,
        args: &[Expr],
    ) -> Result<Control> {
        let key = self.cursor_key(cursor);
        if let Some(query) = query {
            let (columns, result) = self.run_query(query)?;
            self.cursors.insert(
                key.clone(),
                Portal {
                    rows: result.rows,
                    columns,
                    position: 0,
                    scroll: scroll.unwrap_or(false),
                },
            );
            if self.resolve_var(cursor).is_some() {
                self.assign(
                    &Target::Var(cursor.to_owned()),
                    PlValue::Scalar(Datum::Text(key)),
                )?;
            }
            return Ok(Control::Normal);
        }
        let bound = self.bound_cursors.get(&key).cloned();
        if let Some(bound) = bound {
            let mut values = Vec::with_capacity(args.len());
            for expr in args {
                values.push(eval(expr, self)?);
            }
            if values.len() != bound.params.len() {
                return Err(PlpgsqlError::new(
                    sqlstate::UNDEFINED_FUNCTION,
                    format!(
                        "cursor \"{key}\" requires {} arguments, {} supplied",
                        bound.params.len(),
                        values.len()
                    ),
                ));
            }
            let mut frame = Frame::new();
            for (param, value) in bound.params.iter().zip(values) {
                let type_oid = resolve_polymorphic(param.type_oid, &value);
                frame.declare(
                    param.name.clone(),
                    VarSlot::new(PlValue::Scalar(coerce(&value, type_oid)?), type_oid),
                );
            }
            self.frames.push(frame);
            let outcome = self.run_query(&bound.query);
            self.frames.pop();
            let (columns, result) = outcome?;
            let scroll = scroll.or(bound.scroll).unwrap_or(false);
            self.cursors.insert(
                key,
                Portal {
                    rows: result.rows,
                    columns,
                    position: 0,
                    scroll,
                },
            );
            return Ok(Control::Normal);
        }
        if let Some(portal) = self.cursors.get_mut(&key) {
            portal.position = 0;
            Ok(Control::Normal)
        } else {
            Err(cursor_not_found(&key))
        }
    }

    fn exec_call(&mut self, callee: &rusty_sql::ast::Expr) -> Result<Control> {
        if self.kind != RoutineKind::Procedure {
            return Err(PlpgsqlError::new(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "CALL cannot be executed from a function",
            ));
        }
        let (name, args) = match &callee.kind {
            ExprKind::ColumnRef(reference) if reference.parts.len() == 1 => {
                (reference.parts[0].value.clone(), Vec::new())
            }
            ExprKind::Function(call) => {
                let name = call
                    .name
                    .parts
                    .iter()
                    .map(|part| part.value.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                let args = crate::eval::eval_call_arguments(&call.args, self)?;
                (name, args)
            }
            _ => {
                return Err(PlpgsqlError::new(
                    sqlstate::SYNTAX_ERROR,
                    "CALL requires a routine name",
                ));
            }
        };
        let arg_types: Vec<u32> = args.iter().map(|(_, value)| value.type_oid()).collect();
        let values: Vec<Datum> = args.iter().map(|(_, value)| value.clone()).collect();
        let signature = self
            .resolver
            .resolve(&name, &arg_types)
            .ok_or_else(|| undefined_function(&name, &values))?;
        let _ = self.invoke_resolved(signature, &args)?;
        Ok(Control::Normal)
    }

    fn exec_assert(
        &mut self,
        condition: &rusty_sql::ast::Expr,
        message: Option<&rusty_sql::ast::Expr>,
    ) -> Result<Control> {
        let value = eval(condition, self)?;
        if matches!(value, Datum::Bool(true)) {
            return Ok(Control::Normal);
        }
        let message = match message {
            Some(expr) => as_text_or_empty(&eval(expr, self)?),
            None => "assertion failed".to_owned(),
        };
        Err(PlpgsqlError::new(sqlstate::ASSERT_FAILURE, message))
    }

    fn exec_fetch(
        &mut self,
        cursor: &str,
        direction: &FetchDirection,
        into: Option<&IntoClause>,
    ) -> Result<Control> {
        self.check_cursor_variable(cursor)?;
        let key = self.cursor_key(cursor);
        let operation = self.resolve_fetch(direction)?;
        let (rows, columns) = {
            let Some(portal) = self.cursors.get_mut(&key) else {
                return Err(cursor_not_found(&key));
            };
            if !portal.scroll && moves_backward(operation, portal.position) {
                return Err(PlpgsqlError::new("55000", "cursor can only scan forward")
                    .with_hint("Declare it with SCROLL option to enable backward scan."));
            }
            let fetched = apply_fetch(portal, operation);
            (fetched, portal.columns.clone())
        };
        let last = rows.last().cloned();
        self.diagnostics.row_count = rows.len() as u64;
        self.found = !rows.is_empty();
        if into.is_some() && rows.len() > 1 {
            return Err(PlpgsqlError::new(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "FETCH statement cannot return multiple rows",
            ));
        }
        if let Some(into) = into {
            match &last {
                Some(row) => self.assign_row_targets(&into.targets, &columns, row)?,
                None => {
                    for target in &into.targets {
                        self.assign(target, PlValue::Scalar(Datum::Null))?;
                    }
                }
            }
        }
        Ok(Control::Normal)
    }

    fn resolve_fetch(&mut self, direction: &FetchDirection) -> Result<FetchOp> {
        Ok(match direction {
            FetchDirection::Next => FetchOp::Next,
            FetchDirection::Prior => FetchOp::Prior,
            FetchDirection::First => FetchOp::First,
            FetchDirection::Last => FetchOp::Last,
            FetchDirection::All => FetchOp::All,
            FetchDirection::BackwardAll => FetchOp::BackwardAll,
            FetchDirection::Absolute(expr) => FetchOp::Absolute(as_i64(&eval(expr, self)?)?),
            FetchDirection::Relative(expr) => FetchOp::Relative(as_i64(&eval(expr, self)?)?),
            FetchDirection::Forward(expr) => FetchOp::Forward(as_i64(&eval(expr, self)?)?),
            FetchDirection::Backward(expr) => FetchOp::Backward(as_i64(&eval(expr, self)?)?),
        })
    }

    /// Rejects an unopened `refcursor` variable used as a cursor.
    fn check_cursor_variable(&self, cursor: &str) -> Result<()> {
        if let Some(PlValue::Scalar(Datum::Null)) = self.resolve_var(cursor) {
            return Err(PlpgsqlError::new(
                sqlstate::NULL_VALUE_NOT_ALLOWED,
                format!("cursor variable \"{cursor}\" is null"),
            ));
        }
        Ok(())
    }

    fn cursor_key(&self, cursor: &str) -> String {
        match self.resolve_var(cursor) {
            Some(PlValue::Scalar(Datum::Text(name))) => name,
            _ => cursor.to_owned(),
        }
    }

    fn diagnostic_value(&self, item: DiagnosticItem) -> Datum {
        let text = |value: &Option<String>| Datum::Text(value.clone().unwrap_or_default());
        match item {
            DiagnosticItem::RowCount => Datum::Int8(self.diagnostics.row_count as i64),
            DiagnosticItem::ResultOid | DiagnosticItem::PgNodeOid => Datum::Null,
            DiagnosticItem::PgRoutineOid => {
                if self.routine_oid == 0 {
                    Datum::Null
                } else {
                    Datum::Oid(self.routine_oid)
                }
            }
            DiagnosticItem::ReturnedSqlstate => text(&self.diagnostics.sqlstate),
            DiagnosticItem::ColumnName => text(&self.diagnostics.column_name),
            DiagnosticItem::ConstraintName => text(&self.diagnostics.constraint_name),
            DiagnosticItem::PgDatatypeName => text(&self.diagnostics.datatype_name),
            DiagnosticItem::MessageText => text(&self.diagnostics.message_text),
            DiagnosticItem::TableName => text(&self.diagnostics.table_name),
            DiagnosticItem::SchemaName => text(&self.diagnostics.schema_name),
            DiagnosticItem::PgExceptionDetail => text(&self.diagnostics.detail),
            DiagnosticItem::PgExceptionHint => text(&self.diagnostics.hint),
            DiagnosticItem::PgExceptionContext | DiagnosticItem::PgContext => {
                text(&self.diagnostics.context)
            }
        }
    }

    fn exec_sql(&mut self, statement: &SqlStmt) -> Result<Control> {
        let (sql, params) = self.substitute(&statement.sql)?;
        let result = self.run_sql(&sql, &params)?;
        self.found = !result.rows.is_empty() || result.row_count() > 0;
        self.diagnostics.row_count = result.row_count();
        if let Some(into) = &statement.into {
            let columns = if statement.columns.is_empty() {
                &result.columns
            } else {
                &statement.columns
            };
            self.assign_result(&into.targets, &result.rows, statement.strict, columns)?;
        }
        Ok(Control::Normal)
    }

    fn run_sql(&mut self, sql: &str, params: &[Datum]) -> Result<SpiResult> {
        let param_types: Vec<u32> = params.iter().map(Datum::type_oid).collect();
        let plan = self
            .spi
            .prepare(sql, &param_types)
            .map_err(PlpgsqlError::from)?;
        self.spi.execute(&plan, params).map_err(PlpgsqlError::from)
    }

    fn run_query(&mut self, query: &Query) -> Result<(Vec<String>, SpiResult)> {
        match query {
            Query::Static { sql, columns } => {
                let (sql, params) = self.substitute(sql)?;
                let result = self.run_sql(&sql, &params)?;
                let columns = if columns.is_empty() {
                    result.columns.clone()
                } else {
                    columns.clone()
                };
                Ok((columns, result))
            }
            Query::Dynamic { sql, using } => {
                let sql_value = eval(sql, self)?;
                let sql_text = as_text_or_empty(&sql_value);
                let mut params = Vec::with_capacity(using.len());
                for expr in using {
                    params.push(eval(expr, self)?);
                }
                let result = self
                    .spi
                    .execute_dynamic(&sql_text, &params)
                    .map_err(PlpgsqlError::from)?;
                let columns = result.columns.clone();
                Ok((columns, result))
            }
        }
    }

    fn is_record_target(&self, target: &Target) -> bool {
        if !matches!(target, Target::Var(_)) {
            return false;
        }
        self.find_slot(target.variable()).is_some_and(|slot| {
            slot.type_oid == OID_INVALID || matches!(slot.value, PlValue::Row(_))
        })
    }

    fn assign_result(
        &mut self,
        targets: &[Target],
        rows: &[Vec<Datum>],
        strict: bool,
        columns: &[String],
    ) -> Result<()> {
        if rows.len() > 1 && strict {
            return Err(PlpgsqlError::new(
                sqlstate::TOO_MANY_ROWS,
                "query returned more than one row",
            ));
        }
        let Some(row) = rows.first() else {
            if strict {
                return Err(PlpgsqlError::new(
                    sqlstate::NO_DATA_FOUND,
                    "query returned no rows",
                ));
            }
            for target in targets {
                self.assign(target, PlValue::Scalar(Datum::Null))?;
            }
            return Ok(());
        };
        if targets.len() == 1 && self.is_record_target(&targets[0]) {
            let record = Row::from_row(columns, row);
            self.assign(&targets[0], PlValue::Row(record))?;
            return Ok(());
        }
        if targets.len() != row.len() {
            return Err(PlpgsqlError::new(
                sqlstate::DATATYPE_MISMATCH,
                format!(
                    "query returned {} columns but {} variables were declared",
                    row.len(),
                    targets.len()
                ),
            ));
        }
        for (target, value) in targets.iter().zip(row) {
            self.assign(target, PlValue::Scalar(value.clone()))?;
        }
        Ok(())
    }

    fn assign_row(&mut self, target: &Target, columns: &[String], row: &[Datum]) -> Result<()> {
        if self.is_record_target(target) {
            let record = Row::from_row(columns, row);
            return self.assign(target, PlValue::Row(record));
        }
        if row.len() != 1 {
            return Err(PlpgsqlError::new(
                sqlstate::DATATYPE_MISMATCH,
                format!(
                    "query returned {} columns but the loop variable is scalar",
                    row.len()
                ),
            ));
        }
        self.assign(target, PlValue::Scalar(row[0].clone()))
    }

    fn assign_row_targets(
        &mut self,
        targets: &[Target],
        columns: &[String],
        row: &[Datum],
    ) -> Result<()> {
        if targets.len() == 1 && self.is_record_target(&targets[0]) {
            let record = Row::from_row(columns, row);
            return self.assign(&targets[0], PlValue::Row(record));
        }
        if targets.len() != row.len() {
            return Err(PlpgsqlError::new(
                sqlstate::DATATYPE_MISMATCH,
                format!(
                    "query returned {} columns but {} variables were declared",
                    row.len(),
                    targets.len()
                ),
            ));
        }
        for (target, value) in targets.iter().zip(row) {
            self.assign(target, PlValue::Scalar(value.clone()))?;
        }
        Ok(())
    }

    // -- SQL text rewriting ------------------------------------------------

    fn substitute(&self, sql: &str) -> Result<(String, Vec<Datum>)> {
        let tokens =
            lex(sql).map_err(|error| PlpgsqlError::syntax(error.message, error.position))?;
        let first = tokens
            .first()
            .and_then(Self::token_word)
            .unwrap_or_default();
        if matches!(
            first.as_str(),
            "create"
                | "drop"
                | "alter"
                | "truncate"
                | "set"
                | "show"
                | "vacuum"
                | "analyze"
                | "comment"
                | "copy"
                | "explain"
                | "prepare"
                | "deallocate"
        ) {
            return Ok((sql.to_owned(), Vec::new()));
        }
        let max_param = tokens
            .iter()
            .filter_map(|token| match token.kind {
                TokenKind::Parameter(index) => Some(index),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let mut params = Vec::with_capacity(max_param as usize);
        for index in 1..=max_param {
            params.push(
                self.param_names
                    .get(index as usize - 1)
                    .and_then(|name| self.resolve_var(name))
                    .map(|value| value.as_datum())
                    .unwrap_or(Datum::Null),
            );
        }
        let mut next = max_param + 1;
        let insert_columns = insert_column_range(&tokens);
        let mut replacements: Vec<(Span, String, Datum)> = Vec::new();
        let mut skip_until = 0;
        for index in 0..tokens.len() {
            if index < skip_until {
                continue;
            }
            let token = &tokens[index];
            if insert_columns
                .as_ref()
                .is_some_and(|(start, end)| index >= *start && index <= *end)
            {
                continue;
            }
            let TokenKind::Ident(name) = &token.kind else {
                continue;
            };
            // Replace a record field reference such as `NEW.id` or `OLD.v`.
            if matches!(
                tokens.get(index + 1).map(|token| &token.kind),
                Some(TokenKind::Punct(Punct::Dot))
            ) && let Some(field_token) = tokens.get(index + 2)
            {
                let field_name = match &field_token.kind {
                    TokenKind::Ident(value) | TokenKind::QuotedIdent(value) => Some(value.clone()),
                    _ => None,
                };
                if let Some(field_name) = field_name
                    && let Some(PlValue::Row(row)) =
                        self.resolve_var(&name.to_ascii_lowercase())
                    && let Some(value) = row
                        .fields
                        .iter()
                        .find(|(field, _)| {
                            field == &field_name || field.eq_ignore_ascii_case(&field_name)
                        })
                        .map(|(_, value)| value.clone())
                {
                    let span = Span {
                        start: token.span.start,
                        end: field_token.span.end,
                    };
                    replacements.push((span, format!("${next}"), value));
                    next += 1;
                    skip_until = index + 3;
                    continue;
                }
            }
            let previous = index.checked_sub(1).map(|index| &tokens[index]);
            if let Some(previous) = previous {
                if matches!(
                    previous.kind,
                    TokenKind::Punct(Punct::Dot | Punct::DoubleColon)
                ) {
                    continue;
                }
                if let Some(word) = Self::token_word(previous) {
                    if matches!(
                        word.as_str(),
                        "as" | "into"
                            | "from"
                            | "update"
                            | "join"
                            | "table"
                            | "delete"
                            | "truncate"
                            | "cursor"
                    ) {
                        continue;
                    }
                }
            }
            if matches!(
                tokens.get(index + 1).map(|token| &token.kind),
                Some(TokenKind::Punct(Punct::LeftParen))
            ) {
                continue;
            }
            let key = name.to_ascii_lowercase();
            let Some(value) = self.resolve_var(&key) else {
                continue;
            };
            let Some(datum) = scalar_datum(value) else {
                continue;
            };
            replacements.push((token.span, format!("${next}"), datum));
            next += 1;
        }
        if replacements.is_empty() {
            return Ok((sql.to_owned(), params));
        }
        let mut output = String::with_capacity(sql.len());
        let mut last = 0;
        for (span, replacement, value) in replacements {
            output.push_str(&sql[last..span.start]);
            output.push_str(&replacement);
            last = span.end;
            params.push(value);
        }
        output.push_str(&sql[last..]);
        Ok((output, params))
    }

    fn token_word(token: &Token) -> Option<String> {
        match &token.kind {
            TokenKind::Ident(value) => Some(value.to_ascii_lowercase()),
            TokenKind::Keyword(keyword) => Some(keyword.as_str().to_ascii_lowercase()),
            _ => None,
        }
    }

    // -- limits ------------------------------------------------------------

    fn check_deadline(&self) -> Result<()> {
        if let Some(deadline) = self.deadline {
            if Instant::now() >= deadline {
                return Err(PlpgsqlError::new(
                    sqlstate::QUERY_CANCELED,
                    "canceling statement due to statement timeout",
                ));
            }
        }
        Ok(())
    }

    fn count_iteration(&self, counter: &mut u64) -> Result<()> {
        *counter += 1;
        if *counter > self.max_iterations {
            return Err(PlpgsqlError::new(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                format!("loop iteration limit of {} exceeded", self.max_iterations),
            ));
        }
        Ok(())
    }

    /// Implicitly declares a loop variable when the body has not declared it.
    fn ensure_loop_variable(&mut self, name: &str, initial: PlValue, type_oid: u32) {
        if self.find_slot(name).is_some() {
            return;
        }
        if let Some(frame) = self.frames.last_mut() {
            frame.declare(name.to_owned(), VarSlot::new(initial, type_oid));
        }
    }
}

impl EvalContext for Runtime<'_> {
    fn lookup(&self, parts: &[String]) -> Option<Datum> {
        self.lookup_datum(parts)
    }

    fn parameter(&self, index: u32) -> Option<Datum> {
        let name = self.param_names.get(index.saturating_sub(1) as usize)?;
        self.resolve_var(name).map(|value| value.as_datum())
    }

    fn registry(&self) -> &Registry {
        &self.registry
    }

    fn call_function(
        &mut self,
        name: &str,
        args: &[(Option<String>, Datum)],
    ) -> Option<Result<Datum>> {
        let arg_types: Vec<u32> = args.iter().map(|(_, value)| value.type_oid()).collect();
        let signature = self.resolver.resolve(name, &arg_types)?;
        Some(self.invoke_resolved(signature, args))
    }

    fn eval_subquery(&mut self, expr: &Expr) -> Option<Result<Datum>> {
        Some(self.run_subquery(expr))
    }
}

impl Runtime<'_> {
    /// Binds named and positional arguments to a signature, filling defaults,
    /// then runs it.
    fn invoke_resolved(
        &mut self,
        signature: FunctionSignature,
        args: &[(Option<String>, Datum)],
    ) -> Result<Datum> {
        let values = self.bind_arguments(&signature, args)?;
        let outcome = self.resolver.call(signature.clone(), &values, self.spi);
        match outcome {
            Ok(result) => {
                self.rows.extend(result.rows.iter().cloned());
                self.notices.extend(result.notices.iter().cloned());
                self.diagnostics.row_count = if result.rows.is_empty() {
                    1
                } else {
                    result.rows.len() as u64
                };
                self.found = true;
                function_result(&signature, &result)
            }
            Err(error) => Err(error),
        }
    }

    /// Reorders arguments, applies parameter defaults and coerces types.
    fn bind_arguments(
        &mut self,
        signature: &FunctionSignature,
        args: &[(Option<String>, Datum)],
    ) -> Result<Vec<Datum>> {
        let count = signature.arg_types.len();
        let mut bound: Vec<Option<Datum>> = vec![None; count];
        let mut position = 0;
        let mut named = false;
        for (name, value) in args {
            match name {
                None => {
                    if named {
                        return Err(PlpgsqlError::new(
                            sqlstate::SYNTAX_ERROR,
                            "positional argument cannot follow named argument",
                        ));
                    }
                    if position >= count {
                        return Err(signature_error(signature, args));
                    }
                    bound[position] = Some(value.clone());
                    position += 1;
                }
                Some(name) => {
                    named = true;
                    let index = signature
                        .arg_names
                        .iter()
                        .position(|candidate| candidate == name)
                        .ok_or_else(|| signature_error(signature, args))?;
                    if bound[index].is_some() {
                        return Err(PlpgsqlError::new(
                            sqlstate::AMBIGUOUS_FUNCTION,
                            format!("argument name \"{name}\" used more than once"),
                        ));
                    }
                    bound[index] = Some(value.clone());
                }
            }
        }
        let mut values = Vec::with_capacity(count);
        for index in 0..count {
            let value = match bound[index].take() {
                Some(value) => value,
                None => match signature
                    .arg_defaults
                    .get(index)
                    .and_then(|value| value.as_ref())
                {
                    Some(default) => {
                        let expr = crate::parser::parse_expression(default)?;
                        eval(&expr, self)?
                    }
                    None => return Err(signature_error(signature, args)),
                },
            };
            let declared = signature.arg_types[index];
            let target = resolve_polymorphic(declared, &value);
            let value = if declared == crate::OID_ANYARRAY {
                value
            } else {
                coerce(&value, target)?
            };
            values.push(value);
        }
        Ok(values)
    }

    /// Evaluates a subquery expression through the SPI.
    fn run_subquery(&mut self, expr: &Expr) -> Result<Datum> {
        match &expr.kind {
            ExprKind::Subquery(select) => {
                let sql = select.span.text(self.source).to_owned();
                let rows = self.query_rows(&sql)?;
                match rows.len() {
                    0 => Ok(Datum::Null),
                    1 => {
                        let row = &rows[0];
                        if row.len() != 1 {
                            return Err(PlpgsqlError::new(
                                sqlstate::SYNTAX_ERROR,
                                "subquery must return only one column",
                            ));
                        }
                        Ok(row[0].clone())
                    }
                    _ => Err(PlpgsqlError::new(
                        sqlstate::CARDINALITY_VIOLATION,
                        "more than one row returned by a subquery used as an expression",
                    )),
                }
            }
            ExprKind::Exists(select) => {
                let sql = select.span.text(self.source).to_owned();
                let rows = self.query_rows(&sql)?;
                Ok(Datum::Bool(!rows.is_empty()))
            }
            ExprKind::InSubquery {
                expr: left,
                subquery,
                negated,
            } => {
                let left = eval(left.as_ref(), self)?;
                let sql = subquery.span.text(self.source).to_owned();
                let rows = self.query_rows(&sql)?;
                let mut saw_null = left.is_null();
                let mut found = false;
                for row in rows {
                    if row.len() != 1 {
                        return Err(PlpgsqlError::new(
                            sqlstate::SYNTAX_ERROR,
                            "subquery has too many columns",
                        ));
                    }
                    let candidate = &row[0];
                    if candidate.is_null() {
                        saw_null = true;
                    } else if !left.is_null()
                        && matches!(
                            self.registry
                                .call("eq", &[left.clone(), candidate.clone()])
                                .map_err(func_error)?,
                            Datum::Bool(true)
                        )
                    {
                        found = true;
                        break;
                    }
                }
                Ok(if found {
                    Datum::Bool(!*negated)
                } else if saw_null {
                    Datum::Null
                } else {
                    Datum::Bool(*negated)
                })
            }
            ExprKind::AnyAll(any_all) => {
                let (left_expr, right_items) = match &any_all.right {
                    rusty_sql::ast::AnyAllRight::Subquery(select) => {
                        let left =
                            split_any_all(self.source, expr)?.ok_or_else(unsupported_subquery)?;
                        let sql = select.span.text(self.source).to_owned();
                        let rows = self.query_rows(&sql)?;
                        let mut items = Vec::with_capacity(rows.len());
                        for row in rows {
                            if row.len() != 1 {
                                return Err(PlpgsqlError::new(
                                    sqlstate::SYNTAX_ERROR,
                                    "subquery has too many columns",
                                ));
                            }
                            items.push(row[0].clone());
                        }
                        (left, items)
                    }
                    rusty_sql::ast::AnyAllRight::Array(array) => {
                        let left =
                            split_any_all(self.source, expr)?.ok_or_else(unsupported_subquery)?;
                        let value = eval(array, self)?;
                        let items = match value {
                            Datum::Array(items) => items,
                            Datum::Null => Vec::new(),
                            other => vec![other],
                        };
                        (left, items)
                    }
                };
                let left = eval(&left_expr, self)?;
                let mut saw_true = false;
                let mut saw_false = false;
                let mut saw_null = false;
                for item in right_items {
                    let value = self.compare_operator(&any_all.op, &left, &item)?;
                    match value {
                        Datum::Bool(true) => saw_true = true,
                        Datum::Bool(false) => saw_false = true,
                        Datum::Null => saw_null = true,
                        other => {
                            return Err(PlpgsqlError::new(
                                sqlstate::DATATYPE_MISMATCH,
                                format!(
                                    "operator did not return boolean but {}",
                                    other.type_name()
                                ),
                            ));
                        }
                    }
                }
                let result = match any_all.quantifier {
                    rusty_sql::ast::Quantifier::Any | rusty_sql::ast::Quantifier::Some => {
                        if saw_true {
                            Some(true)
                        } else if saw_null {
                            None
                        } else {
                            Some(false)
                        }
                    }
                    rusty_sql::ast::Quantifier::All => {
                        if saw_false {
                            Some(false)
                        } else if saw_null {
                            None
                        } else {
                            Some(true)
                        }
                    }
                };
                Ok(result.map_or(Datum::Null, Datum::Bool))
            }
            _ => Err(unsupported_subquery()),
        }
    }

    /// Runs a query through the SPI and returns its rows.
    fn query_rows(&mut self, sql: &str) -> Result<Vec<Vec<Datum>>> {
        let (sql, params) = self.substitute(sql)?;
        let result = self.run_sql(&sql, &params)?;
        self.diagnostics.row_count = result.row_count();
        Ok(result.rows)
    }

    /// Applies one comparison operator through the registry.
    fn compare_operator(
        &self,
        op: &rusty_sql::ast::BinaryOp,
        left: &Datum,
        right: &Datum,
    ) -> Result<Datum> {
        use rusty_sql::ast::BinaryOp;

        let name = match op {
            BinaryOp::Eq => "eq",
            BinaryOp::NotEq => "ne",
            BinaryOp::Lt => "lt",
            BinaryOp::LtEq => "le",
            BinaryOp::Gt => "gt",
            BinaryOp::GtEq => "ge",
            _ => return Err(unsupported_subquery()),
        };
        self.registry
            .call(name, &[left.clone(), right.clone()])
            .map_err(func_error)
    }
}

/// Returns the `0A000` error for an unsupported subquery form.
fn unsupported_subquery() -> PlpgsqlError {
    PlpgsqlError::new(
        sqlstate::FEATURE_NOT_SUPPORTED,
        "this subquery form is not supported in PL/pgSQL expressions",
    )
}

/// Splits `left op ANY (query)` into the left expression and the raw text.
fn split_any_all(source: &str, expr: &Expr) -> Result<Option<Expr>> {
    let text = expr.span.text(source);
    let tokens = lex(text).map_err(|error| PlpgsqlError::syntax(error.message, error.position))?;
    let mut index = 0;
    while index + 3 < tokens.len() {
        let operator = match &tokens[index].kind {
            TokenKind::Operator(operator)
                if matches!(
                    operator.as_str(),
                    "=" | "<>" | "!=" | "<" | "<=" | ">" | ">="
                ) =>
            {
                operator.clone()
            }
            _ => {
                index += 1;
                continue;
            }
        };
        let _ = operator;
        let quantifier = tokens.get(index + 1).and_then(token_word_lower);
        if !matches!(quantifier.as_deref(), Some("any" | "all" | "some")) {
            index += 1;
            continue;
        }
        if !matches!(
            tokens.get(index + 2).map(|token| &token.kind),
            Some(TokenKind::Punct(Punct::LeftParen))
        ) {
            index += 1;
            continue;
        }
        let left_text = text[..tokens[index].span.start].trim();
        let left = crate::parser::parse_expression(left_text)?;
        return Ok(Some(left));
    }
    Ok(None)
}

/// Returns the lower-cased word of a token.
fn token_word_lower(token: &Token) -> Option<String> {
    match &token.kind {
        TokenKind::Ident(value) => Some(value.to_ascii_lowercase()),
        TokenKind::Keyword(keyword) => Some(keyword.as_str().to_ascii_lowercase()),
        _ => None,
    }
}

/// Builds the `42883` error for a call that matches no signature.
fn signature_error(
    signature: &FunctionSignature,
    args: &[(Option<String>, Datum)],
) -> PlpgsqlError {
    let rendered: Vec<String> = args
        .iter()
        .map(|(name, value)| match name {
            Some(name) => format!("{name} => {}", value.type_name()),
            None => value.type_name().to_owned(),
        })
        .collect();
    PlpgsqlError::new(
        sqlstate::UNDEFINED_FUNCTION,
        format!(
            "function {}({}) does not exist",
            signature.name,
            rendered.join(", ")
        ),
    )
}

/// Maps a nested call result to the datum an expression sees.
fn function_result(signature: &FunctionSignature, result: &CallResult) -> Result<Datum> {
    if signature.out_params.is_empty() {
        return Ok(result.value.clone());
    }
    let values = match result.rows.last() {
        Some(row) => row.clone(),
        None => match &result.value {
            Datum::Array(items) => items.clone(),
            Datum::Null => Vec::new(),
            other => vec![other.clone()],
        },
    };
    if signature.out_params.len() == 1 {
        Ok(values.first().cloned().unwrap_or(Datum::Null))
    } else {
        Ok(Datum::Array(values))
    }
}

/// Builds the `42883` error for a call with no matching signature.
fn undefined_function(name: &str, args: &[Datum]) -> PlpgsqlError {
    let types: Vec<&str> = args.iter().map(Datum::type_name).collect();
    PlpgsqlError::new(
        sqlstate::UNDEFINED_FUNCTION,
        format!("function {name}({}) does not exist", types.join(", ")),
    )
}

/// Builds the `42883` error for a call with the wrong number of arguments.
fn argument_count_error(expected: usize, actual: usize) -> PlpgsqlError {
    PlpgsqlError::new(
        sqlstate::UNDEFINED_FUNCTION,
        format!("function requires {expected} arguments, {actual} supplied"),
    )
}

/// Binds a polymorphic return type to the resolved input parameter type.
fn resolve_return_type(declared: u32, runtime: &Runtime<'_>, params: &[ParamDef]) -> u32 {
    if declared == crate::OID_ANYARRAY {
        return OID_INVALID;
    }
    if !is_polymorphic(declared) {
        return declared;
    }
    for param in params.iter().filter(|param| param.mode.is_input()) {
        if let Some(slot) = runtime
            .frames
            .first()
            .and_then(|frame| frame.vars.get(&param.name))
        {
            if slot.type_oid != OID_INVALID {
                return slot.type_oid;
            }
        }
    }
    OID_INVALID
}

/// Collects the slices a `FOREACH ... SLICE n` loop visits.
fn collect_slices(value: &Datum, dimensions: usize, out: &mut Vec<Datum>) {
    if dimensions == 0 {
        match value {
            Datum::Array(items) => {
                for item in items {
                    collect_slices(item, 0, out);
                }
            }
            other => out.push(other.clone()),
        }
        return;
    }
    match value {
        Datum::Array(items) => {
            if array_dimensions(value) <= dimensions {
                out.push(value.clone());
            } else {
                for item in items {
                    collect_slices(item, dimensions, out);
                }
            }
        }
        other => out.push(other.clone()),
    }
}

/// Returns the number of nested array dimensions of a value.
fn array_dimensions(value: &Datum) -> usize {
    match value {
        Datum::Array(items) => 1 + items.iter().map(array_dimensions).max().unwrap_or(0),
        _ => 0,
    }
}

/// Declares the `TG_*`, `NEW` and `OLD` variables of a trigger body.
fn install_trigger_variables(runtime: &mut Runtime<'_>, context: &TriggerContext) {
    let argv = Datum::Array(
        context
            .argv
            .iter()
            .map(|arg| Datum::Text(arg.clone()))
            .collect(),
    );
    let new = context.new.as_ref().map_or(PlValue::null(), |fields| {
        PlValue::Row(Row {
            fields: fields.clone(),
        })
    });
    let old = context.old.as_ref().map_or(PlValue::null(), |fields| {
        PlValue::Row(Row {
            fields: fields.clone(),
        })
    });
    let frame = &mut runtime.frames[0];
    let text = |value: &str| VarSlot::new(PlValue::Scalar(Datum::Text(value.to_owned())), OID_TEXT);
    frame.declare("tg_name".to_owned(), text(&context.name));
    frame.declare("tg_when".to_owned(), text(context.when.as_str()));
    frame.declare("tg_level".to_owned(), text(context.level.as_str()));
    frame.declare("tg_op".to_owned(), text(context.op.as_str()));
    frame.declare("tg_table_name".to_owned(), text(&context.table_name));
    frame.declare("tg_relname".to_owned(), text(&context.table_name));
    frame.declare("tg_table_schema".to_owned(), text(&context.table_schema));
    frame.declare(
        "tg_nargs".to_owned(),
        VarSlot::new(
            PlValue::Scalar(Datum::Int4(
                i32::try_from(context.argv.len()).unwrap_or(i32::MAX),
            )),
            OID_INT4,
        ),
    );
    frame.declare(
        "tg_relid".to_owned(),
        VarSlot::new(PlValue::Scalar(Datum::Oid(context.relid)), 26),
    );
    frame.declare(
        "tg_argv".to_owned(),
        VarSlot::new(PlValue::Scalar(argv), OID_INVALID),
    );
    frame.declare("new".to_owned(), VarSlot::new(new, OID_INVALID));
    frame.declare("old".to_owned(), VarSlot::new(old, OID_INVALID));
}

/// Returns the value of a stacked diagnostics item.
fn stacked_diagnostic_value(error: &PlpgsqlError, item: DiagnosticItem) -> Datum {
    let text = |value: &Option<String>| Datum::Text(value.clone().unwrap_or_default());
    let field = |select: fn(&crate::error::ErrorFields) -> &Option<String>| match &error.fields {
        Some(fields) => text(select(fields)),
        None => Datum::Text(String::new()),
    };
    match item {
        DiagnosticItem::ReturnedSqlstate => Datum::Text(error.sqlstate.clone()),
        DiagnosticItem::MessageText => Datum::Text(error.message.clone()),
        DiagnosticItem::PgExceptionDetail => text(&error.detail.as_ref().map(|d| d.to_string())),
        DiagnosticItem::PgExceptionHint => text(&error.hint.as_ref().map(|h| h.to_string())),
        DiagnosticItem::PgExceptionContext | DiagnosticItem::PgContext => {
            Datum::Text(error.context.join("\n"))
        }
        DiagnosticItem::ColumnName => field(|fields| &fields.column_name),
        DiagnosticItem::ConstraintName => field(|fields| &fields.constraint_name),
        DiagnosticItem::TableName => field(|fields| &fields.table_name),
        DiagnosticItem::SchemaName => field(|fields| &fields.schema_name),
        DiagnosticItem::PgDatatypeName => field(|fields| &fields.datatype_name),
        DiagnosticItem::RowCount
        | DiagnosticItem::ResultOid
        | DiagnosticItem::PgRoutineOid
        | DiagnosticItem::PgNodeOid => Datum::Null,
    }
}

/// Returns `true` when a handler matches `sqlstate`.
fn handler_matches(handler: &ExceptionHandler, sqlstate: &str) -> bool {
    handler
        .conditions
        .iter()
        .any(|condition| condition_matches(condition, sqlstate))
}

/// Returns `true` when one condition matches `sqlstate`.
fn condition_matches(condition: &Condition, sqlstate: &str) -> bool {
    match condition {
        Condition::Others => true,
        Condition::SqlState(code) => {
            if code.len() >= 5 {
                sqlstate == code
            } else {
                sqlstate.starts_with(code)
            }
        }
        Condition::Name(name) => crate::error::condition_sqlstate(name).is_some_and(|code| {
            if code.len() >= 5 {
                sqlstate == code
            } else {
                sqlstate.starts_with(code)
            }
        }),
    }
}

/// Resolves a user-written `ERRCODE` value to a five-character SQLSTATE.
fn normalize_errcode(text: &str) -> Result<String> {
    if text.len() == 5 {
        return Ok(text.to_ascii_uppercase());
    }
    crate::error::condition_sqlstate(&text.to_ascii_lowercase())
        .map(str::to_owned)
        .ok_or_else(|| {
            PlpgsqlError::new(
                sqlstate::INVALID_PARAMETER_VALUE,
                format!("unrecognized exception condition \"{text}\""),
            )
        })
}

/// Formats a `RAISE` message, replacing `%` with argument text and `%%` with
/// a literal percent sign.
fn format_raise(message: &str, args: &[Datum]) -> Result<String> {
    let mut output = String::with_capacity(message.len());
    let mut arg_index = 0;
    let mut chars = message.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '%' {
            output.push(character);
            continue;
        }
        match chars.peek() {
            Some('%') => {
                chars.next();
                output.push('%');
            }
            _ => match args.get(arg_index) {
                Some(arg) => {
                    output.push_str(&raise_text(arg));
                    arg_index += 1;
                }
                None => {
                    return Err(PlpgsqlError::new(
                        sqlstate::SYNTAX_ERROR,
                        "too few parameters specified for RAISE",
                    ));
                }
            },
        }
    }
    if arg_index < args.len() {
        return Err(PlpgsqlError::new(
            sqlstate::SYNTAX_ERROR,
            "too many parameters specified for RAISE",
        ));
    }
    Ok(output)
}

/// Renders one `RAISE` argument the way PostgreSQL does.
fn raise_text(value: &Datum) -> String {
    match value {
        Datum::Null => "<NULL>".to_owned(),
        other => other.to_string(),
    }
}

/// Converts a variable value to a scalar datum for SQL parameter binding.
fn scalar_datum(value: PlValue) -> Option<Datum> {
    match value {
        PlValue::Scalar(datum) => Some(datum),
        PlValue::Row(_) => None,
    }
}

/// Renders a variable value as a datum for expression evaluation.
fn value_for_expr(value: &PlValue) -> Datum {
    match value {
        PlValue::Scalar(datum) => datum.clone(),
        PlValue::Row(row) => row
            .fields
            .first()
            .map(|(_, value)| value.clone())
            .unwrap_or(Datum::Null),
    }
}

/// Converts a return value to a result row.
fn value_to_row(value: &PlValue) -> Vec<Datum> {
    match value {
        PlValue::Scalar(datum) => vec![datum.clone()],
        PlValue::Row(row) => row.fields.iter().map(|(_, value)| value.clone()).collect(),
    }
}

/// Matches an `EXIT`/`CONTINUE` target against a loop label.
fn label_matches(target: &Option<String>, label: &Option<String>) -> bool {
    match target {
        None => true,
        Some(target) => label.as_deref() == Some(target.as_str()),
    }
}

/// Builds the undefined-variable error.
fn undefined_variable(name: &str) -> PlpgsqlError {
    PlpgsqlError::new(
        sqlstate::UNDEFINED_COLUMN,
        format!("variable \"{name}\" does not exist"),
    )
}

/// Builds the unknown-cursor error.
fn cursor_not_found(name: &str) -> PlpgsqlError {
    PlpgsqlError::new(
        sqlstate::INVALID_CURSOR_NAME,
        format!("cursor \"{name}\" does not exist"),
    )
}

/// Returns the byte range of an `INSERT INTO table (columns)` column list.
fn insert_column_range(tokens: &[Token]) -> Option<(usize, usize)> {
    let word_at = |index: usize| -> Option<String> {
        tokens.get(index).and_then(|token| match &token.kind {
            TokenKind::Ident(value) => Some(value.to_ascii_lowercase()),
            TokenKind::Keyword(keyword) => Some(keyword.as_str().to_ascii_lowercase()),
            _ => None,
        })
    };
    if word_at(0).as_deref() != Some("insert") {
        return None;
    }
    let mut index = 0;
    while index < tokens.len() && word_at(index).as_deref() != Some("into") {
        index += 1;
    }
    index += 1;
    if index >= tokens.len() {
        return None;
    }
    index += 1;
    while index + 1 < tokens.len() && matches!(tokens[index].kind, TokenKind::Punct(Punct::Dot)) {
        index += 2;
    }
    if !matches!(
        tokens.get(index).map(|token| &token.kind),
        Some(TokenKind::Punct(Punct::LeftParen))
    ) {
        return None;
    }
    let start = index;
    let mut depth = 0i32;
    while index < tokens.len() {
        match tokens[index].kind {
            TokenKind::Punct(Punct::LeftParen) => depth += 1,
            TokenKind::Punct(Punct::RightParen) => {
                depth -= 1;
                if depth == 0 {
                    return Some((start, index));
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Returns the source span of a statement.
fn statement_span(statement: &Stmt) -> Span {
    match statement {
        Stmt::Assignment { span, .. }
        | Stmt::Perform { span, .. }
        | Stmt::If { span, .. }
        | Stmt::Case { span, .. }
        | Stmt::Loop { span, .. }
        | Stmt::While { span, .. }
        | Stmt::ForRange { span, .. }
        | Stmt::ForQuery { span, .. }
        | Stmt::ForEach { span, .. }
        | Stmt::Exit { span, .. }
        | Stmt::Continue { span, .. }
        | Stmt::Return { span, .. }
        | Stmt::ReturnNext { span, .. }
        | Stmt::ReturnQuery { span, .. }
        | Stmt::Raise { span, .. }
        | Stmt::Execute { span, .. }
        | Stmt::GetDiagnostics { span, .. }
        | Stmt::Open { span, .. }
        | Stmt::Fetch { span, .. }
        | Stmt::Move { span, .. }
        | Stmt::Close { span, .. }
        | Stmt::Call { span, .. }
        | Stmt::Assert { span, .. }
        | Stmt::Null { span }
        | Stmt::Transaction { span, .. } => *span,
        Stmt::Sql(sql) => sql.span,
        Stmt::Block(block) => block.span,
    }
}

/// Applies one resolved fetch operation to a cursor.
///
/// `position` counts the rows already consumed, so it is also the number of
/// the current row (zero before the first row). Rows are returned in fetch
/// order, which is reverse order for backward fetches.
fn apply_fetch(portal: &mut Portal, operation: FetchOp) -> Vec<Vec<Datum>> {
    let len = portal.rows.len();
    let mut fetched = Vec::new();
    let forward = |portal: &mut Portal, count: i64, fetched: &mut Vec<Vec<Datum>>| {
        let want = usize::try_from(count).unwrap_or(usize::MAX);
        for _ in 0..want {
            let Some(row) = portal.rows.get(portal.position) else {
                break;
            };
            fetched.push(row.clone());
            portal.position += 1;
        }
    };
    match operation {
        FetchOp::Next => forward(portal, 1, &mut fetched),
        FetchOp::Prior => {
            if portal.position >= 2 {
                portal.position -= 1;
                fetched.push(portal.rows[portal.position - 1].clone());
            } else {
                portal.position = 0;
            }
        }
        FetchOp::First => {
            if len > 0 {
                portal.position = 1;
                fetched.push(portal.rows[0].clone());
            }
        }
        FetchOp::Last => {
            if len > 0 {
                portal.position = len;
                fetched.push(portal.rows[len - 1].clone());
            }
        }
        FetchOp::Absolute(value) => {
            let target = if value > 0 {
                usize::try_from(value).unwrap_or(usize::MAX)
            } else if value == 0 {
                0
            } else {
                let back = usize::try_from(-value).unwrap_or(usize::MAX);
                (len + 1).saturating_sub(back)
            };
            portal.position = target.min(len);
            if target >= 1 && target <= len {
                fetched.push(portal.rows[target - 1].clone());
            }
        }
        FetchOp::Relative(value) => {
            if value == 0 {
                if portal.position >= 1 {
                    fetched.push(portal.rows[portal.position - 1].clone());
                }
            } else if value > 0 {
                forward(portal, value, &mut fetched);
            } else {
                backward(portal, -value, &mut fetched);
            }
        }
        FetchOp::Forward(value) => {
            if value >= 0 {
                forward(portal, value, &mut fetched);
            } else {
                backward(portal, -value, &mut fetched);
            }
        }
        FetchOp::Backward(value) => {
            if value >= 0 {
                backward(portal, value, &mut fetched);
            } else {
                forward(portal, -value, &mut fetched);
            }
        }
        FetchOp::All => forward(portal, i64::MAX, &mut fetched),
        FetchOp::BackwardAll => backward(portal, i64::MAX, &mut fetched),
    }
    fetched
}

/// Fetches `count` rows backward from the cursor position.
fn backward(portal: &mut Portal, count: i64, fetched: &mut Vec<Vec<Datum>>) {
    let want = usize::try_from(count).unwrap_or(usize::MAX);
    for _ in 0..want {
        if portal.position == 0 {
            break;
        }
        portal.position -= 1;
        fetched.push(portal.rows[portal.position].clone());
    }
}

/// A `FETCH` direction with its offset expression already evaluated.
#[derive(Clone, Copy)]
enum FetchOp {
    Next,
    Prior,
    First,
    Last,
    Absolute(i64),
    Relative(i64),
    Forward(i64),
    Backward(i64),
    All,
    BackwardAll,
}

/// Rejects assignments to variables declared `CONSTANT` before execution.
///
/// PostgreSQL reports this while compiling the function body, so a dead
/// branch that assigns a constant still fails.
fn check_constant_assignments(block: &Block) -> Result<()> {
    let mut scopes: Vec<HashMap<String, bool>> = Vec::new();
    check_block_constants(block, &mut scopes)
}

fn check_block_constants(block: &Block, scopes: &mut Vec<HashMap<String, bool>>) -> Result<()> {
    let mut scope = HashMap::new();
    for declaration in &block.declarations {
        scope.insert(declaration.name.clone(), declaration.constant);
    }
    scopes.push(scope);
    let outcome = (|| {
        check_body_constants(&block.body, scopes)?;
        for handler in &block.handlers {
            let mut handler_scope = HashMap::new();
            handler_scope.insert("sqlstate".to_owned(), true);
            handler_scope.insert("sqlerrm".to_owned(), true);
            scopes.push(handler_scope);
            let outcome = check_body_constants(&handler.body, scopes);
            scopes.pop();
            outcome?;
        }
        Ok(())
    })();
    scopes.pop();
    outcome
}

fn check_body_constants(body: &[Stmt], scopes: &mut Vec<HashMap<String, bool>>) -> Result<()> {
    for statement in body {
        check_stmt_constants(statement, scopes)?;
    }
    Ok(())
}

fn check_stmt_constants(statement: &Stmt, scopes: &mut Vec<HashMap<String, bool>>) -> Result<()> {
    let check_into =
        |into: &Option<IntoClause>, scopes: &mut Vec<HashMap<String, bool>>| -> Result<()> {
            if let Some(into) = into {
                for target in &into.targets {
                    check_target_constant(target, scopes)?;
                }
            }
            Ok(())
        };
    match statement {
        Stmt::Assignment { target, .. } => check_target_constant(target, scopes),
        Stmt::Sql(statement) => check_into(&statement.into, scopes),
        Stmt::Execute { into, .. } => check_into(into, scopes),
        Stmt::Fetch { into, .. } => check_into(into, scopes),
        Stmt::GetDiagnostics { items, .. } => {
            for (target, _) in items {
                check_target_constant(target, scopes)?;
            }
            Ok(())
        }
        Stmt::If {
            branches,
            else_body,
            ..
        } => {
            for (_, body) in branches {
                check_body_constants(body, scopes)?;
            }
            if let Some(body) = else_body {
                check_body_constants(body, scopes)?;
            }
            Ok(())
        }
        Stmt::Case {
            whens, else_body, ..
        } => {
            for (_, body) in whens {
                check_body_constants(body, scopes)?;
            }
            if let Some(body) = else_body {
                check_body_constants(body, scopes)?;
            }
            Ok(())
        }
        Stmt::Loop { body, .. }
        | Stmt::While { body, .. }
        | Stmt::ForRange { body, .. }
        | Stmt::ForQuery { body, .. }
        | Stmt::ForEach { body, .. } => check_body_constants(body, scopes),
        Stmt::Block(block) => check_block_constants(block, scopes),
        Stmt::Perform { .. }
        | Stmt::Exit { .. }
        | Stmt::Continue { .. }
        | Stmt::Return { .. }
        | Stmt::ReturnNext { .. }
        | Stmt::ReturnQuery { .. }
        | Stmt::Raise { .. }
        | Stmt::Open { .. }
        | Stmt::Move { .. }
        | Stmt::Close { .. }
        | Stmt::Null { .. }
        | Stmt::Call { .. }
        | Stmt::Assert { .. }
        | Stmt::Transaction { .. } => Ok(()),
    }
}

/// Errors when `target` resolves to a `CONSTANT` variable.
fn check_target_constant(target: &Target, scopes: &[HashMap<String, bool>]) -> Result<()> {
    let name = target.variable();
    for scope in scopes.iter().rev() {
        if let Some(&constant) = scope.get(name) {
            if constant {
                return Err(PlpgsqlError::new(
                    sqlstate::ASSIGNMENT_ERROR,
                    format!("variable \"{name}\" is declared CONSTANT"),
                ));
            }
            break;
        }
    }
    Ok(())
}

/// Returns the error for an `EXIT` or `CONTINUE` that leaves the routine.
fn exit_outside_loop(command: &str, label: &Option<String>) -> PlpgsqlError {
    match label {
        Some(label) => PlpgsqlError::new(
            sqlstate::SYNTAX_ERROR,
            format!(
                "there is no label \"{label}\" attached to any block or loop enclosing this statement"
            ),
        ),
        None => PlpgsqlError::new(
            sqlstate::SYNTAX_ERROR,
            format!("{command} cannot be used outside a loop, unless it has a label"),
        ),
    }
}

/// Returns whether `operation` would move the cursor behind its position.
fn moves_backward(operation: FetchOp, position: usize) -> bool {
    match operation {
        FetchOp::Prior => position > 0,
        FetchOp::Backward(value) => value > 0 && position > 0,
        FetchOp::Forward(value) => value < 0 && position > 0,
        FetchOp::Relative(value) => value < 0 && position > 0,
        FetchOp::BackwardAll => position > 0,
        FetchOp::Absolute(value) => {
            let target = if value >= 0 {
                usize::try_from(value).unwrap_or(usize::MAX)
            } else {
                usize::try_from(-value).unwrap_or(usize::MAX)
            };
            value < 0 || target < position
        }
        FetchOp::Next | FetchOp::First | FetchOp::Last | FetchOp::All => false,
    }
}
