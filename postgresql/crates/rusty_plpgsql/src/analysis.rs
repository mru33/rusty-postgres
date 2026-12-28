//! Compile-time static analysis of PL/pgSQL bodies.
//!
//! The pass runs over the parsed block tree before execution and reports
//! problems that are visible without running the function: unused variables,
//! shadowing, unreachable code, loops that cannot terminate, statically
//! obvious type mismatches, unknown functions and exception-handler issues.

use std::collections::{HashMap, HashSet};

use rusty_funcs::Registry;
use rusty_sql::ast::{BinaryOp, Expr, ExprKind, Literal, UnaryOp};
use rusty_sql::lexer::{TokenKind, lex};
use rusty_sql::span::Span;
use rusty_types::oid::{
    OID_BOOL, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_INTERVAL,
    OID_JSON, OID_JSONB, OID_NAME, OID_NUMERIC, OID_TEXT, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ,
    OID_TIMETZ,
};

use crate::ast::{Block, Condition, DeclType, FetchDirection, Query, RaiseLevel, Stmt, Target};
use crate::exec::{ParamDef, ParamMode};
use crate::resolver::FunctionResolver;
use crate::types::{is_array_type, type_oid_for_name};

/// Severity of one analysis message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnalysisLevel {
    /// A construct that cannot work as written.
    Error,
    /// A suspicious construct that still runs.
    Warning,
    /// Informational note.
    Info,
}

impl AnalysisLevel {
    /// Returns the PostgreSQL-style severity name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warning => "WARNING",
            Self::Info => "INFO",
        }
    }
}

/// One diagnostic produced by the analysis pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnalysisMessage {
    /// Severity.
    pub level: AnalysisLevel,
    /// Human-readable message.
    pub message: String,
    /// Byte offset in the function source, when known.
    pub position: Option<usize>,
    /// Extra context entries.
    pub context: Vec<String>,
}

impl AnalysisMessage {
    /// Creates a message.
    #[must_use]
    pub fn new(level: AnalysisLevel, message: impl Into<String>, position: Option<usize>) -> Self {
        Self {
            level,
            message: message.into(),
            position,
            context: Vec::new(),
        }
    }

    /// Adds one context entry.
    #[must_use]
    pub fn with_context(mut self, entry: impl Into<String>) -> Self {
        self.context.push(entry.into());
        self
    }
}

/// Result of analyzing a function body.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlpgsqlAnalysis {
    /// Diagnostics with level [`AnalysisLevel::Error`].
    pub errors: Vec<AnalysisMessage>,
    /// Diagnostics with level [`AnalysisLevel::Warning`] or
    /// [`AnalysisLevel::Info`].
    pub warnings: Vec<AnalysisMessage>,
}

impl PlpgsqlAnalysis {
    /// Returns `true` when nothing was reported.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.errors.is_empty() && self.warnings.is_empty()
    }

    /// Returns `true` when at least one error was reported.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }

    /// Iterates over every message, errors first.
    pub fn messages(&self) -> impl Iterator<Item = &AnalysisMessage> {
        self.errors.iter().chain(self.warnings.iter())
    }

    fn push(&mut self, message: AnalysisMessage) {
        if message.level == AnalysisLevel::Error {
            self.errors.push(message);
        } else {
            self.warnings.push(message);
        }
    }
}

/// Runs the analysis pass over a parsed block.
pub(crate) fn analyze(
    program: &Block,
    params: &[ParamDef],
    return_type: u32,
    source: &str,
    resolver: Option<&dyn FunctionResolver>,
) -> PlpgsqlAnalysis {
    let mut analyzer = Analyzer {
        source,
        params,
        return_type,
        resolver,
        registry: Registry::bootstrap(),
        scopes: Vec::new(),
        labels: Vec::new(),
        handler_depth: 0,
        block_handlers: Vec::new(),
        record_fields: HashMap::new(),
        cursor_columns: HashMap::new(),
        next_id: 0,
        analysis: PlpgsqlAnalysis::default(),
    };
    analyzer.run(program);
    analyzer.analysis
}

/// A statically inferred expression type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ty {
    /// A concrete type OID.
    Known(u32),
    /// SQL `NULL`, compatible with everything.
    Null,
    /// Not inferable without executing the query.
    Unknown,
}

impl Ty {
    fn oid(self) -> Option<u32> {
        match self {
            Self::Known(oid) => Some(oid),
            Self::Null | Self::Unknown => None,
        }
    }
}

/// One variable binding in a lexical scope.
struct VarInfo {
    id: usize,
    name: String,
    type_oid: u32,
    is_record: bool,
    is_out: bool,
    position: usize,
    used: bool,
    used_in_handler: bool,
}

/// A block's variable scope.
#[derive(Default)]
struct Scope {
    vars: Vec<VarInfo>,
}

struct Analyzer<'a> {
    source: &'a str,
    params: &'a [ParamDef],
    return_type: u32,
    resolver: Option<&'a dyn FunctionResolver>,
    registry: Registry,
    scopes: Vec<Scope>,
    labels: Vec<String>,
    handler_depth: usize,
    block_handlers: Vec<bool>,
    record_fields: HashMap<usize, Option<HashSet<String>>>,
    cursor_columns: HashMap<String, Vec<String>>,
    next_id: usize,
    analysis: PlpgsqlAnalysis,
}

impl<'a> Analyzer<'a> {
    // -- entry point -------------------------------------------------------

    fn run(&mut self, program: &Block) {
        let _ = self.return_type;
        self.scopes.push(Scope::default());
        for param in self.input_params() {
            self.declare_variable(&param.name, param.type_oid, false, false, true, 0);
        }
        for param in self
            .params
            .iter()
            .filter(|param| param.mode == ParamMode::Out)
        {
            self.declare_variable(&param.name, param.type_oid, false, true, true, 0);
        }
        self.analyze_block_contents(program);
        self.pop_scope();
    }

    fn input_params(&self) -> Vec<&'a ParamDef> {
        self.params
            .iter()
            .filter(|param| param.mode.is_input())
            .collect()
    }

    // -- scopes ------------------------------------------------------------

    fn find_var(&self, name: &str) -> Option<&VarInfo> {
        for scope in self.scopes.iter().rev() {
            if let Some(var) = scope.vars.iter().find(|var| var.name == name) {
                return Some(var);
            }
        }
        None
    }

    fn use_variable(&mut self, name: &str) -> Option<(u32, bool, usize)> {
        let in_handler = self.handler_depth > 0;
        for scope in self.scopes.iter_mut().rev() {
            if let Some(var) = scope.vars.iter_mut().find(|var| var.name == name) {
                if in_handler {
                    var.used_in_handler = true;
                } else {
                    var.used = true;
                }
                return Some((var.type_oid, var.is_record, var.id));
            }
        }
        None
    }

    fn declare_variable(
        &mut self,
        name: &str,
        type_oid: u32,
        is_record: bool,
        is_out: bool,
        is_param: bool,
        position: usize,
    ) -> usize {
        if let Some(outer) = self.find_var(name) {
            let shadow_line = self.line_of(position);
            let outer_line = self.line_of(outer.position);
            let message = AnalysisMessage::new(
                AnalysisLevel::Warning,
                format!("variable \"{name}\" shadows a declaration from line {outer_line}"),
                Some(position),
            )
            .with_context(format!("line {shadow_line}"));
            self.analysis.push(message);
        }
        let id = self.next_id;
        self.next_id += 1;
        let _ = is_param;
        if is_record {
            self.record_fields.insert(id, None);
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.vars.push(VarInfo {
                id,
                name: name.to_owned(),
                type_oid,
                is_record,
                is_out,
                position,
                used: false,
                used_in_handler: false,
            });
        }
        id
    }

    fn pop_scope(&mut self) {
        let Some(scope) = self.scopes.pop() else {
            return;
        };
        for var in scope.vars {
            if var.used || var.is_out {
                continue;
            }
            if var.used_in_handler {
                self.info(
                    format!(
                        "variable \"{}\" is only referenced in exception handlers",
                        var.name
                    ),
                    var.position,
                );
            } else {
                self.warning(
                    format!("variable \"{}\" is declared but never used", var.name),
                    var.position,
                );
            }
        }
    }

    fn is_label(&self, name: &str) -> bool {
        self.labels.iter().rev().any(|label| label == name)
    }

    // -- messages ----------------------------------------------------------

    fn message(
        &mut self,
        level: AnalysisLevel,
        message: impl Into<String>,
        position: usize,
    ) -> AnalysisMessage {
        let message = AnalysisMessage::new(level, message, Some(position));
        self.analysis.push(message.clone());
        message
    }

    fn error(&mut self, message: impl Into<String>, position: usize) -> AnalysisMessage {
        self.message(AnalysisLevel::Error, message, position)
    }

    fn warning(&mut self, message: impl Into<String>, position: usize) -> AnalysisMessage {
        self.message(AnalysisLevel::Warning, message, position)
    }

    fn info(&mut self, message: impl Into<String>, position: usize) -> AnalysisMessage {
        self.message(AnalysisLevel::Info, message, position)
    }

    fn line_of(&self, position: usize) -> usize {
        self.source
            .get(..position.min(self.source.len()))
            .map(|prefix| prefix.matches('\n').count() + 1)
            .unwrap_or(1)
    }

    // -- blocks ------------------------------------------------------------

    fn analyze_block_contents(&mut self, block: &Block) {
        if let Some(label) = &block.label {
            self.labels.push(label.clone());
        }
        self.block_handlers.push(!block.handlers.is_empty());
        for declaration in &block.declarations {
            self.analyze_declaration(declaration);
        }
        self.analyze_stmt_list(&block.body);
        self.check_handlers(block);
        for handler in &block.handlers {
            self.handler_depth += 1;
            self.analyze_stmt_list(&handler.body);
            self.handler_depth -= 1;
        }
        self.block_handlers.pop();
        if block.label.is_some() {
            self.labels.pop();
        }
    }

    fn analyze_block(&mut self, block: &Block) {
        self.scopes.push(Scope::default());
        self.analyze_block_contents(block);
        self.pop_scope();
    }

    fn analyze_declaration(&mut self, declaration: &crate::ast::Declaration) {
        let (type_oid, is_record) = match &declaration.kind {
            DeclType::Named(name) => {
                let oid = type_oid_for_name(name);
                let record = oid == rusty_types::oid::OID_INVALID
                    || name.trim().eq_ignore_ascii_case("record");
                (oid, record && !is_array_type(name))
            }
            DeclType::TypeOf { .. } => (OID_TEXT, false),
            DeclType::RowType { .. } | DeclType::Record => (rusty_types::oid::OID_INVALID, true),
            DeclType::RefCursor => (OID_TEXT, false),
            DeclType::Cursor { params, query, .. } => {
                if let Query::Static { columns, .. } = query {
                    self.cursor_columns
                        .insert(declaration.name.clone(), columns.clone());
                }
                for param in params {
                    let _ = param;
                }
                (OID_TEXT, false)
            }
        };
        self.declare_variable(
            &declaration.name,
            type_oid,
            is_record,
            false,
            false,
            declaration.span.start,
        );
        if let Some(default) = &declaration.default {
            let value = self.analyze_expr(default);
            self.check_assignment(Ty::Known(type_oid), value, declaration.span.start);
        }
    }

    fn check_handlers(&mut self, block: &Block) {
        let mut seen: Vec<Condition> = Vec::new();
        let mut others_seen = false;
        for handler in &block.handlers {
            if others_seen {
                self.warning(
                    "exception handler is unreachable after WHEN OTHERS",
                    handler.span.start,
                );
            }
            for condition in &handler.conditions {
                if seen.contains(condition) {
                    self.warning(
                        format!(
                            "duplicate exception condition {}",
                            describe_condition(condition)
                        ),
                        handler.span.start,
                    );
                } else {
                    if matches!(condition, Condition::Others) {
                        others_seen = true;
                    }
                    seen.push(condition.clone());
                }
            }
        }
    }

    // -- statement lists ---------------------------------------------------

    fn analyze_stmt_list(&mut self, statements: &[Stmt]) {
        let mut terminated = false;
        for statement in statements {
            if terminated {
                self.warning("unreachable statement", span_of(statement).start);
                break;
            }
            self.analyze_stmt(statement);
            if self.terminates(statement) {
                terminated = true;
            }
        }
    }

    fn analyze_stmt(&mut self, statement: &Stmt) {
        match statement {
            Stmt::Assignment {
                target,
                value,
                span,
            } => {
                let target_type = self.analyze_target(target);
                let value_type = self.analyze_expr(value);
                self.check_assignment(target_type, value_type, span.start);
            }
            Stmt::Sql(sql) => {
                self.mark_sql_uses(&sql.sql);
                if let Some(into) = &sql.into {
                    for target in &into.targets {
                        self.analyze_target(target);
                    }
                    if into.targets.len() == 1 {
                        self.note_record_columns(&into.targets[0], &sql.columns);
                    }
                }
            }
            Stmt::Perform { sql, .. } => {
                self.mark_sql_uses(&format!("SELECT {sql}"));
            }
            Stmt::If {
                branches,
                else_body,
                ..
            } => {
                for (condition, body) in branches {
                    let ty = self.analyze_expr(condition);
                    self.require_bool(ty, condition.span.start);
                    self.analyze_stmt_list(body);
                }
                if let Some(body) = else_body {
                    self.analyze_stmt_list(body);
                }
            }
            Stmt::Case {
                operand,
                whens,
                else_body,
                ..
            } => {
                let operand_type = operand.as_ref().map(|operand| self.analyze_expr(operand));
                for (condition, body) in whens {
                    let condition_type = self.analyze_expr(condition);
                    match operand_type {
                        Some(operand_type) => {
                            self.check_comparable(
                                operand_type,
                                condition_type,
                                condition.span.start,
                                "=",
                            );
                        }
                        None => self.require_bool(condition_type, condition.span.start),
                    }
                    self.analyze_stmt_list(body);
                }
                if let Some(body) = else_body {
                    self.analyze_stmt_list(body);
                }
            }
            Stmt::Loop { label, body, span } => {
                self.analyze_stmt_list(body);
                if !loop_can_exit(body, label, false) {
                    self.warning("loop can never terminate (no EXIT)", span.start);
                }
            }
            Stmt::While {
                label,
                condition,
                body,
                span,
            } => {
                let ty = self.analyze_expr(condition);
                self.require_bool(ty, condition.span.start);
                self.analyze_stmt_list(body);
                if is_true_literal(condition) && !loop_can_exit(body, label, false) {
                    self.warning(
                        "loop can never terminate (WHILE true without EXIT)",
                        span.start,
                    );
                }
            }
            Stmt::ForRange {
                var,
                lower,
                upper,
                step,
                body,
                ..
            } => {
                let _ = self.analyze_expr(lower);
                let _ = self.analyze_expr(upper);
                if let Some(step) = step {
                    let _ = self.analyze_expr(step);
                }
                self.ensure_loop_variable(var, OID_INT4, false);
                self.analyze_stmt_list(body);
            }
            Stmt::ForQuery {
                var, query, body, ..
            } => {
                let columns = self.analyze_query(query);
                self.ensure_loop_variable(var, rusty_types::oid::OID_INVALID, true);
                self.note_loop_record_columns(var, &columns);
                self.analyze_stmt_list(body);
            }
            Stmt::ForEach {
                var,
                slice,
                array,
                body,
                ..
            } => {
                if let Some(slice) = slice {
                    let _ = self.analyze_expr(slice);
                }
                let _ = self.analyze_expr(array);
                self.ensure_loop_variable(var, rusty_types::oid::OID_INVALID, false);
                self.analyze_stmt_list(body);
            }
            Stmt::Exit { when, .. } | Stmt::Continue { when, .. } => {
                if let Some(when) = when {
                    let ty = self.analyze_expr(when);
                    self.require_bool(ty, when.span.start);
                }
            }
            Stmt::Return { value, .. } | Stmt::ReturnNext { value, .. } => {
                if let Some(value) = value {
                    let _ = self.analyze_expr(value);
                }
            }
            Stmt::ReturnQuery { query, .. } => {
                self.analyze_query(query);
            }
            Stmt::Raise {
                level,
                message,
                args,
                options,
                span,
            } => {
                if message.is_none() && options.is_empty() && self.handler_depth == 0 {
                    self.error(
                        "RAISE without parameters cannot be used outside an exception handler",
                        span.start,
                    );
                }
                if let Some(message) = message {
                    let _ = self.analyze_expr(message);
                }
                for arg in args {
                    let _ = self.analyze_expr(arg);
                }
                for option in options {
                    let _ = self.analyze_expr(&option.value);
                }
                let _ = level;
            }
            Stmt::Execute {
                sql,
                into,
                using,
                span,
                ..
            } => {
                let _ = self.analyze_expr(sql);
                for expr in using {
                    let _ = self.analyze_expr(expr);
                }
                if let Some(into) = into {
                    for target in &into.targets {
                        self.analyze_target(target);
                    }
                }
                let _ = span;
            }
            Stmt::GetDiagnostics { items, .. } => {
                for (target, _) in items {
                    self.analyze_target(target);
                }
            }
            Stmt::Open {
                cursor,
                query,
                args,
                ..
            } => {
                let _ = self.use_variable(cursor);
                for arg in args {
                    let _ = self.analyze_expr(arg);
                }
                if let Some(query) = query {
                    let columns = self.analyze_query(query);
                    if !columns.is_empty() {
                        self.cursor_columns.insert(cursor.clone(), columns);
                    }
                }
            }
            Stmt::Fetch {
                cursor,
                direction,
                into,
                ..
            } => {
                let _ = self.use_variable(cursor);
                self.analyze_direction(direction);
                if let Some(into) = into {
                    for target in &into.targets {
                        self.analyze_target(target);
                    }
                    if into.targets.len() == 1 {
                        if let Some(columns) = self.cursor_columns.get(cursor).cloned() {
                            self.note_record_columns(&into.targets[0], &columns);
                        }
                    }
                }
            }
            Stmt::Move {
                cursor, direction, ..
            } => {
                let _ = self.use_variable(cursor);
                self.analyze_direction(direction);
            }
            Stmt::Close { cursor, .. } => {
                let _ = self.use_variable(cursor);
            }
            Stmt::Null { .. } | Stmt::Transaction { .. } => {}
            Stmt::Call { callee, .. } => {
                let _ = self.analyze_expr(callee);
            }
            Stmt::Assert {
                condition, message, ..
            } => {
                let ty = self.analyze_expr(condition);
                self.require_bool(ty, condition.span.start);
                if let Some(message) = message {
                    let _ = self.analyze_expr(message);
                }
            }
            Stmt::Block(block) => self.analyze_block(block),
        }
    }

    fn analyze_direction(&mut self, direction: &FetchDirection) {
        match direction {
            FetchDirection::Absolute(expr)
            | FetchDirection::Relative(expr)
            | FetchDirection::Forward(expr)
            | FetchDirection::Backward(expr) => {
                let _ = self.analyze_expr(expr);
            }
            FetchDirection::Next
            | FetchDirection::Prior
            | FetchDirection::First
            | FetchDirection::Last
            | FetchDirection::All
            | FetchDirection::BackwardAll => {}
        }
    }

    fn analyze_query(&mut self, query: &Query) -> Vec<String> {
        match query {
            Query::Static { sql, columns } => {
                self.mark_sql_uses(sql);
                columns.clone()
            }
            Query::Dynamic { sql, using } => {
                let _ = self.analyze_expr(sql);
                for expr in using {
                    let _ = self.analyze_expr(expr);
                }
                Vec::new()
            }
        }
    }

    fn ensure_loop_variable(&mut self, name: &str, type_oid: u32, is_record: bool) {
        if self.use_variable(name).is_some() {
            return;
        }
        let id = self.declare_variable(name, type_oid, is_record, false, false, 0);
        if let Some(scope) = self.scopes.last_mut() {
            if let Some(var) = scope.vars.iter_mut().find(|var| var.id == id) {
                var.used = true;
            }
        }
    }

    fn note_loop_record_columns(&mut self, name: &str, columns: &[String]) {
        if columns.is_empty() {
            return;
        }
        if let Some(var) = self.find_var(name) {
            let id = var.id;
            self.record_fields
                .insert(id, Some(columns.iter().cloned().collect()));
        }
    }

    fn note_record_columns(&mut self, target: &Target, columns: &[String]) {
        if columns.is_empty() {
            return;
        }
        let Target::Var(name) = target else {
            return;
        };
        if let Some(var) = self.find_var(name) {
            if var.is_record {
                let id = var.id;
                self.record_fields
                    .insert(id, Some(columns.iter().cloned().collect()));
            }
        }
    }

    // -- targets -----------------------------------------------------------

    fn analyze_target(&mut self, target: &Target) -> Ty {
        match target {
            Target::Var(name) => match self.use_variable(name) {
                Some((type_oid, is_record, _)) => {
                    if is_record {
                        Ty::Unknown
                    } else {
                        Ty::Known(type_oid)
                    }
                }
                None => Ty::Unknown,
            },
            Target::Field(base, field) => {
                if let Some((_, true, id)) = self.use_variable(base) {
                    if let Some(Some(fields)) = self.record_fields.get_mut(&id) {
                        fields.insert(field.clone());
                    }
                }
                Ty::Unknown
            }
        }
    }

    // -- expressions -------------------------------------------------------

    fn analyze_expr(&mut self, expr: &Expr) -> Ty {
        match &expr.kind {
            ExprKind::ColumnRef(reference) => {
                let parts: Vec<String> = reference
                    .parts
                    .iter()
                    .map(|part| part.value.clone())
                    .collect();
                self.analyze_column_ref(&parts, expr.span.start)
            }
            ExprKind::Literal(literal) => literal_type(literal),
            ExprKind::Parameter(index) => {
                self.mark_parameter(*index);
                Ty::Unknown
            }
            ExprKind::Unary { op, expr: operand } => {
                let ty = self.analyze_expr(operand);
                match op {
                    UnaryOp::Not => {
                        self.require_bool(ty, operand.span.start);
                        Ty::Known(OID_BOOL)
                    }
                    UnaryOp::Plus | UnaryOp::Minus | UnaryOp::Other(_) => ty,
                }
            }
            ExprKind::Collate { expr: inner, .. } => self.analyze_expr(inner),
            ExprKind::Binary { op, left, right } => self.analyze_binary(op, left, right),
            ExprKind::IsNull { expr: inner, .. } | ExprKind::Nested(inner) => {
                let ty = self.analyze_expr(inner);
                if matches!(&expr.kind, ExprKind::IsNull { .. }) {
                    Ty::Known(OID_BOOL)
                } else {
                    ty
                }
            }
            ExprKind::IsBool { expr: inner, .. } => {
                let _ = self.analyze_expr(inner);
                Ty::Known(OID_BOOL)
            }
            ExprKind::IsJson { expr: inner, .. } => {
                let _ = self.analyze_expr(inner);
                Ty::Known(OID_BOOL)
            }
            ExprKind::IsDistinctFrom { left, right, .. } => {
                let _ = self.analyze_expr(left);
                let _ = self.analyze_expr(right);
                Ty::Known(OID_BOOL)
            }
            ExprKind::Between {
                expr: value,
                low,
                high,
                ..
            } => {
                let value_ty = self.analyze_expr(value);
                let low_ty = self.analyze_expr(low);
                let high_ty = self.analyze_expr(high);
                self.check_comparable(value_ty, low_ty, expr.span.start, ">=");
                self.check_comparable(value_ty, high_ty, expr.span.start, "<=");
                Ty::Known(OID_BOOL)
            }
            ExprKind::InList {
                expr: value, list, ..
            } => {
                let value_ty = self.analyze_expr(value);
                for item in list {
                    let item_ty = self.analyze_expr(item);
                    self.check_comparable(value_ty, item_ty, expr.span.start, "=");
                }
                Ty::Known(OID_BOOL)
            }
            ExprKind::InSubquery { expr: value, .. } => {
                let _ = self.analyze_expr(value);
                self.mark_span_uses(expr.span);
                Ty::Known(OID_BOOL)
            }
            ExprKind::Like {
                expr: value,
                pattern,
                escape,
                ..
            } => {
                let value_ty = self.analyze_expr(value);
                let pattern_ty = self.analyze_expr(pattern);
                if let Some(escape) = escape {
                    let _ = self.analyze_expr(escape);
                }
                self.check_comparable(value_ty, pattern_ty, expr.span.start, "~~");
                Ty::Known(OID_BOOL)
            }
            ExprKind::Case(case) => {
                let operand_type = case
                    .operand
                    .as_ref()
                    .map(|operand| self.analyze_expr(operand));
                let mut results = Vec::new();
                for when in &case.whens {
                    let condition_type = self.analyze_expr(&when.condition);
                    match operand_type {
                        Some(operand_type) => self.check_comparable(
                            operand_type,
                            condition_type,
                            when.span.start,
                            "=",
                        ),
                        None => self.require_bool(condition_type, when.span.start),
                    }
                    results.push(self.analyze_expr(&when.result));
                }
                if let Some(else_result) = &case.else_result {
                    results.push(self.analyze_expr(else_result));
                }
                common_type(&results)
            }
            ExprKind::Cast {
                expr: inner,
                type_name,
            } => {
                let _ = self.analyze_expr(inner);
                Ty::Known(type_oid_for_name(&type_name.words.join(" ")))
            }
            ExprKind::Coalesce(items) | ExprKind::Greatest(items) | ExprKind::Least(items) => {
                let mut types = Vec::with_capacity(items.len());
                for item in items {
                    types.push(self.analyze_expr(item));
                }
                common_type(&types)
            }
            ExprKind::NullIf { left, right } => {
                let left_ty = self.analyze_expr(left);
                let right_ty = self.analyze_expr(right);
                self.check_comparable(left_ty, right_ty, expr.span.start, "=");
                left_ty
            }
            ExprKind::Function(call) => self.analyze_function(call, expr.span.start),
            ExprKind::Array(items) | ExprKind::Row(items) | ExprKind::Grouping(items) => {
                for item in items {
                    let _ = self.analyze_expr(item);
                }
                Ty::Unknown
            }
            ExprKind::Subscript {
                expr: inner,
                lower,
                upper,
                ..
            } => {
                let _ = self.analyze_expr(inner);
                if let Some(lower) = lower {
                    let _ = self.analyze_expr(lower);
                }
                if let Some(upper) = upper {
                    let _ = self.analyze_expr(upper);
                }
                Ty::Unknown
            }
            ExprKind::FieldAccess { expr: inner, .. } => {
                let _ = self.analyze_expr(inner);
                Ty::Unknown
            }
            ExprKind::Subquery(_) | ExprKind::Exists(_) | ExprKind::ArraySubquery(_) => {
                self.mark_span_uses(expr.span);
                if matches!(expr.kind, ExprKind::Exists(_)) {
                    Ty::Known(OID_BOOL)
                } else {
                    Ty::Unknown
                }
            }
            ExprKind::AnyAll(any_all) => {
                self.mark_span_uses(expr.span);
                let _ = any_all;
                Ty::Known(OID_BOOL)
            }
            ExprKind::Interval(_) => Ty::Known(OID_INTERVAL),
            ExprKind::CurrentDate => Ty::Known(OID_DATE),
            ExprKind::CurrentTime(_) => Ty::Known(OID_TIMETZ),
            ExprKind::CurrentTimestamp(_) => Ty::Known(OID_TIMESTAMPTZ),
            ExprKind::LocalTime(_) => Ty::Known(OID_TIME),
            ExprKind::LocalTimestamp(_) => Ty::Known(OID_TIMESTAMP),
            ExprKind::TypedLiteral(literal) => {
                Ty::Known(type_oid_for_name(&literal.type_name.words.join(" ")))
            }
            ExprKind::JsonFunction(_)
            | ExprKind::JsonTable(_)
            | ExprKind::Default
            | ExprKind::Error => Ty::Unknown,
        }
    }

    fn analyze_column_ref(&mut self, parts: &[String], position: usize) -> Ty {
        match parts {
            [name] => {
                if let Some((type_oid, is_record, _)) = self.use_variable(name) {
                    if is_record {
                        return Ty::Unknown;
                    }
                    return Ty::Known(type_oid);
                }
                match name.as_str() {
                    "found" => Ty::Known(OID_BOOL),
                    "sqlstate" | "sqlerrm" => Ty::Known(OID_TEXT),
                    _ => Ty::Unknown,
                }
            }
            [first, second] => {
                if self.is_label(first) {
                    if let Some((type_oid, is_record, id)) = self.use_variable(second) {
                        if is_record {
                            self.check_record_field(id, second, None, position);
                            return Ty::Unknown;
                        }
                        return Ty::Known(type_oid);
                    }
                }
                if let Some((_, true, id)) = self.use_variable(first) {
                    self.check_record_field(id, first, Some(second), position);
                }
                Ty::Unknown
            }
            [first, second, third] => {
                if self.is_label(first) {
                    if let Some((_, true, id)) = self.use_variable(second) {
                        self.check_record_field(id, second, Some(third), position);
                    }
                }
                Ty::Unknown
            }
            _ => Ty::Unknown,
        }
    }

    fn check_record_field(
        &mut self,
        id: usize,
        base: &str,
        field: Option<&String>,
        position: usize,
    ) {
        let Some(field) = field else {
            return;
        };
        if let Some(Some(fields)) = self.record_fields.get(&id) {
            if !fields.is_empty() && !fields.contains(field) {
                self.error(
                    format!("record \"{base}\" has no field \"{field}\""),
                    position,
                );
            }
        }
    }

    fn analyze_binary(&mut self, op: &BinaryOp, left: &Expr, right: &Expr) -> Ty {
        let left_ty = self.analyze_expr(left);
        let right_ty = self.analyze_expr(right);
        let position = left.span.start;
        match op {
            BinaryOp::And | BinaryOp::Or => {
                self.require_bool(left_ty, position);
                self.require_bool(right_ty, position);
                Ty::Known(OID_BOOL)
            }
            BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq => {
                self.check_comparable(left_ty, right_ty, position, operator_name(op));
                Ty::Known(OID_BOOL)
            }
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                match (left_ty.oid(), right_ty.oid()) {
                    (Some(left_oid), Some(right_oid)) => {
                        if let Some(result) = arithmetic_result(op, left_oid, right_oid) {
                            Ty::Known(result)
                        } else {
                            self.error(
                                format!(
                                    "operator does not exist: {} {} {}",
                                    rusty_funcs::type_name(left_oid),
                                    operator_name(op),
                                    rusty_funcs::type_name(right_oid)
                                ),
                                position,
                            );
                            Ty::Unknown
                        }
                    }
                    _ => Ty::Unknown,
                }
            }
            BinaryOp::Exp => Ty::Known(OID_FLOAT8),
            BinaryOp::Like
            | BinaryOp::NotLike
            | BinaryOp::ILike
            | BinaryOp::NotILike
            | BinaryOp::SimilarTo
            | BinaryOp::NotSimilarTo => Ty::Known(OID_BOOL),
            BinaryOp::Other(operator) if operator == "||" => Ty::Known(OID_TEXT),
            BinaryOp::Other(_) => Ty::Unknown,
        }
    }

    fn analyze_function(&mut self, call: &rusty_sql::ast::FunctionCall, position: usize) -> Ty {
        let name = call
            .name
            .last()
            .map(|ident| ident.value.clone())
            .unwrap_or_default();
        let qualified = call
            .name
            .parts
            .iter()
            .map(|part| part.value.as_str())
            .collect::<Vec<_>>()
            .join(".");
        let resolved_args = if call.args.iter().any(|arg| {
            matches!(arg, rusty_sql::ast::FunctionArg::Named { .. })
        }) {
            rusty_funcs::function_arg_names(&name).and_then(|names| {
                rusty_sql::ast::resolve_function_arguments(&call.args, names)
                    .ok()
                    .flatten()
            })
        } else {
            None
        };
        let args = resolved_args.as_deref().unwrap_or(&call.args);
        let mut arg_types = Vec::with_capacity(args.len());
        for arg in args {
            let ty = self.analyze_expr(arg.expr());
            arg_types.push(ty.oid().unwrap_or(rusty_types::oid::OID_INVALID));
        }
        if call.star {
            return Ty::Unknown;
        }
        match self.registry.lookup(&name, &arg_types) {
            Ok(definition) => Ty::Known(definition.ret),
            Err(_) => {
                if let Some(signature) = self
                    .resolver
                    .and_then(|resolver| resolver.resolve(&qualified, &arg_types))
                {
                    return Ty::Known(signature.return_type);
                }
                let rendered: Vec<&str> = arg_types
                    .iter()
                    .map(|oid| rusty_funcs::type_name(*oid))
                    .collect();
                let known_name = self
                    .registry
                    .iter()
                    .any(|definition| definition.name == name);
                let message = if known_name {
                    format!(
                        "function {name}({}) does not exist: wrong argument types or count",
                        rendered.join(", ")
                    )
                } else {
                    format!("function {name}({}) does not exist", rendered.join(", "))
                };
                self.error(message, position);
                Ty::Unknown
            }
        }
    }

    fn require_bool(&mut self, ty: Ty, position: usize) {
        if let Ty::Known(oid) = ty {
            if oid != OID_BOOL {
                self.error(
                    format!(
                        "argument of boolean expression must be type boolean, not type {}",
                        rusty_funcs::type_name(oid)
                    ),
                    position,
                );
            }
        }
    }

    fn check_comparable(&mut self, left: Ty, right: Ty, position: usize, operator: &str) {
        if let (Ty::Known(left_oid), Ty::Known(right_oid)) = (left, right) {
            if !comparable(left_oid, right_oid) {
                self.error(
                    format!(
                        "operator does not exist: {} {operator} {}",
                        rusty_funcs::type_name(left_oid),
                        rusty_funcs::type_name(right_oid)
                    ),
                    position,
                );
            }
        }
    }

    fn check_assignment(&mut self, target: Ty, value: Ty, position: usize) {
        if let (Ty::Known(target_oid), Ty::Known(value_oid)) = (target, value) {
            if !assignable(target_oid, value_oid) {
                self.error(
                    format!(
                        "cannot assign type {} to variable of type {}",
                        rusty_funcs::type_name(value_oid),
                        rusty_funcs::type_name(target_oid)
                    ),
                    position,
                );
            }
        }
    }

    // -- helpers -----------------------------------------------------------

    fn mark_parameter(&mut self, index: u32) {
        let name = self
            .input_params()
            .get(index.saturating_sub(1) as usize)
            .map(|param| param.name.clone());
        if let Some(name) = name {
            let _ = self.use_variable(&name);
        }
    }

    fn mark_sql_uses(&mut self, sql: &str) {
        let Ok(tokens) = lex(sql) else {
            return;
        };
        for token in tokens {
            match token.kind {
                TokenKind::Ident(name) => {
                    let _ = self.use_variable(&name);
                }
                TokenKind::QuotedIdent(name) => {
                    let _ = self.use_variable(&name);
                }
                TokenKind::Parameter(index) => self.mark_parameter(index),
                _ => {}
            }
        }
    }

    fn mark_span_uses(&mut self, span: Span) {
        let text = span.text(self.source).to_owned();
        self.mark_sql_uses(&text);
    }

    fn terminates(&self, statement: &Stmt) -> bool {
        match statement {
            Stmt::Return { .. } => true,
            Stmt::Raise {
                level: RaiseLevel::Exception,
                ..
            } => !self.block_handlers.last().copied().unwrap_or(false),
            Stmt::Exit { when: None, .. } | Stmt::Continue { when: None, .. } => true,
            Stmt::Block(block) => self.terminates_list(&block.body),
            Stmt::If {
                branches,
                else_body,
                ..
            } => {
                else_body.is_some()
                    && branches.iter().all(|(_, body)| self.terminates_list(body))
                    && else_body
                        .as_ref()
                        .is_some_and(|body| self.terminates_list(body))
            }
            Stmt::Case {
                whens, else_body, ..
            } => {
                else_body.is_some()
                    && whens.iter().all(|(_, body)| self.terminates_list(body))
                    && else_body
                        .as_ref()
                        .is_some_and(|body| self.terminates_list(body))
            }
            Stmt::Loop { label, body, .. } => !loop_can_exit(body, label, false),
            Stmt::While {
                label,
                condition,
                body,
                ..
            } => is_true_literal(condition) && !loop_can_exit(body, label, false),
            _ => false,
        }
    }

    fn terminates_list(&self, statements: &[Stmt]) -> bool {
        statements
            .iter()
            .any(|statement| self.terminates(statement))
    }
}

/// Describes an exception condition for messages.
fn describe_condition(condition: &Condition) -> String {
    match condition {
        Condition::Others => "OTHERS".to_owned(),
        Condition::Name(name) => name.clone(),
        Condition::SqlState(code) => format!("SQLSTATE '{code}'"),
    }
}

/// Returns the source span of a statement.
fn span_of(statement: &Stmt) -> Span {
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

/// Returns the SQL operator spelling.
fn operator_name(op: &BinaryOp) -> &str {
    match op {
        BinaryOp::Or => "OR",
        BinaryOp::And => "AND",
        BinaryOp::Eq => "=",
        BinaryOp::NotEq => "<>",
        BinaryOp::Lt => "<",
        BinaryOp::LtEq => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::GtEq => ">=",
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        BinaryOp::Mod => "%",
        BinaryOp::Exp => "^",
        BinaryOp::Like => "~~",
        BinaryOp::NotLike => "!~~",
        BinaryOp::ILike => "~~*",
        BinaryOp::NotILike => "!~~*",
        BinaryOp::SimilarTo => "SIMILAR TO",
        BinaryOp::NotSimilarTo => "NOT SIMILAR TO",
        BinaryOp::Other(operator) => operator,
    }
}

/// Infers the type of a literal.
fn literal_type(literal: &Literal) -> Ty {
    match literal {
        Literal::String(_) | Literal::BitString(_) | Literal::HexString(_) => Ty::Known(OID_TEXT),
        Literal::Number(text) => {
            if text.contains('.') || text.contains('e') || text.contains('E') {
                Ty::Known(OID_NUMERIC)
            } else if text.parse::<i32>().is_ok() {
                Ty::Known(OID_INT4)
            } else {
                Ty::Known(OID_INT8)
            }
        }
        Literal::Boolean(_) => Ty::Known(OID_BOOL),
        Literal::Null => Ty::Null,
    }
}

/// Returns the common type of a list, or unknown when they differ.
fn common_type(types: &[Ty]) -> Ty {
    let mut known: Option<u32> = None;
    for ty in types {
        match ty {
            Ty::Known(oid) => match known {
                Some(existing) if existing == *oid => {}
                Some(_) => return Ty::Unknown,
                None => known = Some(*oid),
            },
            Ty::Null | Ty::Unknown => {}
        }
    }
    known.map_or(Ty::Unknown, Ty::Known)
}

/// Returns `true` when two types can be compared.
fn comparable(left: u32, right: u32) -> bool {
    if left == right
        || left == rusty_types::oid::OID_INVALID
        || right == rusty_types::oid::OID_INVALID
    {
        return true;
    }
    if is_numeric(left) && is_numeric(right) {
        return true;
    }
    if is_text(left) && is_text(right) {
        return true;
    }
    if is_temporal(left) && is_temporal(right) {
        return true;
    }
    matches!((left, right), (OID_JSON, OID_JSONB) | (OID_JSONB, OID_JSON))
}

/// Returns `true` when a value of `source` may initialize a `target`.
fn assignable(target: u32, source: u32) -> bool {
    if target == source
        || target == rusty_types::oid::OID_INVALID
        || source == rusty_types::oid::OID_INVALID
    {
        return true;
    }
    if is_numeric(target) && is_numeric(source) {
        return true;
    }
    if is_text(target) {
        return true;
    }
    if is_temporal(target) && is_temporal(source) {
        return true;
    }
    false
}

fn is_numeric(oid: u32) -> bool {
    matches!(
        oid,
        OID_INT2 | OID_INT4 | OID_INT8 | OID_NUMERIC | OID_FLOAT4 | OID_FLOAT8
    )
}

fn is_text(oid: u32) -> bool {
    matches!(oid, OID_TEXT | OID_NAME)
}

fn is_temporal(oid: u32) -> bool {
    matches!(
        oid,
        OID_DATE | OID_TIME | OID_TIMESTAMP | OID_TIMESTAMPTZ | OID_INTERVAL
    )
}

/// Returns the result type of an arithmetic operator, if it is defined.
fn arithmetic_result(op: &BinaryOp, left: u32, right: u32) -> Option<u32> {
    if is_numeric(left) && is_numeric(right) {
        return Some(wider(left, right));
    }
    match (op, left, right) {
        (BinaryOp::Add, OID_DATE, OID_INT4) => Some(OID_DATE),
        (BinaryOp::Sub, OID_DATE, OID_INT4) => Some(OID_DATE),
        (BinaryOp::Sub, OID_DATE, OID_DATE) => Some(OID_INT4),
        (BinaryOp::Add, OID_TIMESTAMP, OID_INTERVAL) => Some(OID_TIMESTAMP),
        (BinaryOp::Sub, OID_TIMESTAMP, OID_INTERVAL) => Some(OID_TIMESTAMP),
        (BinaryOp::Sub, OID_TIMESTAMP, OID_TIMESTAMP) => Some(OID_INTERVAL),
        _ => None,
    }
}

fn wider(left: u32, right: u32) -> u32 {
    fn rank(oid: u32) -> u8 {
        match oid {
            OID_INT2 => 1,
            OID_INT4 => 2,
            OID_INT8 => 3,
            OID_NUMERIC => 4,
            OID_FLOAT4 => 5,
            OID_FLOAT8 => 6,
            _ => 0,
        }
    }
    if rank(left) >= rank(right) {
        left
    } else {
        right
    }
}

/// Returns `true` for a literal boolean `TRUE`.
fn is_true_literal(expr: &Expr) -> bool {
    matches!(&expr.kind, ExprKind::Literal(Literal::Boolean(true)))
}

/// Returns `true` when a loop body contains an `EXIT` that can leave it.
fn loop_can_exit(statements: &[Stmt], target: &Option<String>, nested_loop: bool) -> bool {
    for statement in statements {
        match statement {
            Stmt::Exit { label, .. } => match label {
                None => {
                    if !nested_loop {
                        return true;
                    }
                }
                Some(label) => {
                    if target.as_deref() == Some(label.as_str()) {
                        return true;
                    }
                }
            },
            Stmt::Loop { label, body, .. }
            | Stmt::While { label, body, .. }
            | Stmt::ForRange { label, body, .. }
            | Stmt::ForQuery { label, body, .. }
            | Stmt::ForEach { label, body, .. } => {
                let _ = label;
                if loop_can_exit(body, target, true) {
                    return true;
                }
            }
            Stmt::If {
                branches,
                else_body,
                ..
            } => {
                for (_, body) in branches {
                    if loop_can_exit(body, target, nested_loop) {
                        return true;
                    }
                }
                if let Some(body) = else_body {
                    if loop_can_exit(body, target, nested_loop) {
                        return true;
                    }
                }
            }
            Stmt::Case {
                whens, else_body, ..
            } => {
                for (_, body) in whens {
                    if loop_can_exit(body, target, nested_loop) {
                        return true;
                    }
                }
                if let Some(body) = else_body {
                    if loop_can_exit(body, target, nested_loop) {
                        return true;
                    }
                }
            }
            Stmt::Block(block) if loop_can_exit(&block.body, target, nested_loop) => {
                return true;
            }
            Stmt::Block(_) => {}
            _ => {}
        }
    }
    false
}
