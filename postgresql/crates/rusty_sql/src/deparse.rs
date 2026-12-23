//! Deparsing (pretty-printing) of the raw parse tree back to SQL.
//!
//! [`deparse_statement`] renders a [`Statement`] as SQL that [`parse_sql`]
//! accepts and turns back into an equal tree (spans aside). The default
//! formatting is compact and fits on one line where possible; selects whose
//! compact form exceeds [`DeparseOptions::max_line_width`] are broken over
//! multiple lines with one target per line and each clause on its own line.
//!
//! Comments are not represented in the parse tree, so they are not preserved
//! by deparsing.
//!
//! [`parse_sql`]: crate::parse_sql

use crate::ast::*;
use crate::lexer::Keyword;
use crate::parser::parse_sql;

/// How SQL keywords are spelled in the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeywordCase {
    /// `SELECT`, `FROM`, ...
    Upper,
    /// `select`, `from`, ...
    Lower,
}

/// When identifiers are wrapped in double quotes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteIdentifiers {
    /// Quote only when needed (or when the identifier was quoted in the
    /// source).
    Auto,
    /// Always quote every identifier.
    Always,
}

/// Formatting options for the deparser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeparseOptions {
    /// Number of spaces per indentation level.
    pub indent_width: usize,
    /// Upper- or lower-case SQL keywords.
    pub keyword_case: KeywordCase,
    /// Identifier quoting policy.
    pub quote_identifiers: QuoteIdentifiers,
    /// Soft line width. `usize::MAX` disables multi-line formatting.
    pub max_line_width: usize,
    /// Put the select target list on its own line in multi-line output.
    pub newline_before_select_list: bool,
}

impl Default for DeparseOptions {
    fn default() -> Self {
        Self {
            indent_width: 4,
            keyword_case: KeywordCase::Upper,
            quote_identifiers: QuoteIdentifiers::Auto,
            max_line_width: 80,
            newline_before_select_list: false,
        }
    }
}

impl DeparseOptions {
    /// Options that always produce a single line.
    #[must_use]
    pub fn compact() -> Self {
        Self {
            max_line_width: usize::MAX,
            ..Self::default()
        }
    }
}

/// Deparses one statement with default options.
#[must_use]
pub fn deparse_statement(statement: &Statement) -> String {
    deparse_statement_with(statement, &DeparseOptions::default())
}

/// Deparses one statement with the given options.
#[must_use]
pub fn deparse_statement_with(statement: &Statement, options: &DeparseOptions) -> String {
    let mut deparser = Deparser::new(options.clone());
    deparser.statement(statement);
    deparser.out
}

/// Deparses a list of statements, one per line, each terminated by `;`.
#[must_use]
pub fn deparse_statements(statements: &[Statement]) -> String {
    deparse_statements_with(statements, &DeparseOptions::default())
}

/// Deparses a list of statements with the given options.
#[must_use]
pub fn deparse_statements_with(statements: &[Statement], options: &DeparseOptions) -> String {
    statements
        .iter()
        .map(|statement| match statement {
            Statement::Empty(_) => ";".to_string(),
            other => {
                let mut text = deparse_statement_with(other, options);
                text.push(';');
                text
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Returns `true` when `statement` deparses and reparses to an equal tree.
///
/// Spans are ignored in the comparison.
#[must_use]
pub fn roundtrip_ok(statement: &Statement) -> bool {
    let sql = deparse_statement(statement);
    match parse_sql(&sql) {
        Ok(parsed) if parsed.len() == 1 => {
            structural_debug(&parsed[0]) == structural_debug(statement)
        }
        _ => false,
    }
}

fn structural_debug(statement: &Statement) -> String {
    strip_span_fields(&format!("{statement:?}"))
}

fn strip_span_fields(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(index) = rest.find("Span {") {
        out.push_str(&rest[..index]);
        let candidate = &rest[index..];
        let mut depth = 0usize;
        let mut end = None;
        for (offset, ch) in candidate.char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(offset + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        rest = &candidate[end.unwrap_or(candidate.len())..];
    }
    out.push_str(rest);
    out
}

struct Deparser {
    options: DeparseOptions,
    out: String,
}

impl Deparser {
    fn new(options: DeparseOptions) -> Self {
        Self {
            options,
            out: String::new(),
        }
    }

    // -- output helpers ----------------------------------------------------

    fn push(&mut self, text: &str) {
        self.out.push_str(text);
    }

    fn push_char(&mut self, ch: char) {
        self.out.push(ch);
    }

    fn space(&mut self) {
        self.out.push(' ');
    }

    fn newline(&mut self) {
        self.out.push('\n');
    }

    fn indent(&mut self, level: usize) {
        for _ in 0..level.saturating_mul(self.options.indent_width) {
            self.out.push(' ');
        }
    }

    fn kw(&mut self, word: &str) {
        let text = match self.options.keyword_case {
            KeywordCase::Upper => word.to_ascii_uppercase(),
            KeywordCase::Lower => word.to_ascii_lowercase(),
        };
        self.out.push_str(&text);
    }

    // -- names and literals ------------------------------------------------

    fn ident(&mut self, ident: &Ident) {
        let always = self.options.quote_identifiers == QuoteIdentifiers::Always;
        if always || ident.quoted || self.needs_quotes(&ident.value) {
            self.quoted_ident(&ident.value);
        } else {
            self.push(&ident.value);
        }
    }

    fn bare_word(&mut self, ident: &Ident) {
        let always = self.options.quote_identifiers == QuoteIdentifiers::Always;
        if always || ident.quoted || self.needs_quotes_chars(&ident.value) {
            self.quoted_ident(&ident.value);
        } else {
            self.push(&ident.value);
        }
    }

    fn quoted_ident(&mut self, value: &str) {
        self.push_char('"');
        for ch in value.chars() {
            if ch == '"' {
                self.push_char('"');
            }
            self.push_char(ch);
        }
        self.push_char('"');
    }

    fn needs_quotes(&self, value: &str) -> bool {
        self.needs_quotes_chars(value) || Keyword::lookup(value).is_some()
    }

    fn needs_quotes_chars(&self, value: &str) -> bool {
        if value.is_empty() {
            return true;
        }
        let mut chars = value.chars();
        if chars.next().is_some_and(|c| c.is_ascii_digit()) {
            return true;
        }
        !value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    }

    fn object_name(&mut self, name: &ObjectName) {
        for (index, part) in name.parts.iter().enumerate() {
            if index > 0 {
                self.push_char('.');
            }
            self.ident(part);
        }
    }

    fn dotted_word_name(&mut self, name: &ObjectName) {
        for (index, part) in name.parts.iter().enumerate() {
            if index > 0 {
                self.push_char('.');
            }
            self.bare_word(part);
        }
    }

    fn spaced_word_name(&mut self, name: &ObjectName) {
        for (index, part) in name.parts.iter().enumerate() {
            if index > 0 {
                self.space();
            }
            self.bare_word(part);
        }
    }

    fn alias(&mut self, alias: &Alias) {
        self.push("AS ");
        self.ident(&alias.name);
        if !alias.columns.is_empty() {
            self.push(" (");
            self.ident_list(&alias.columns);
            self.push_char(')');
        }
    }

    fn ident_list(&mut self, idents: &[Ident]) {
        for (index, ident) in idents.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.ident(ident);
        }
    }

    fn string_literal(&mut self, value: &str) {
        let long = value.len() > self.options.max_line_width
            && self.options.max_line_width != usize::MAX
            && (value.contains('\'') || value.contains('\\'));
        if long {
            let mut tag = "$q$".to_string();
            let mut counter = 0usize;
            while value.contains(&tag) {
                counter += 1;
                tag = format!("$q{counter}$");
            }
            self.push(&tag);
            self.push(value);
            self.push(&tag);
        } else if value.contains('\\') {
            self.push("E'");
            for ch in value.chars() {
                match ch {
                    '\'' => self.push("''"),
                    '\\' => self.push("\\\\"),
                    other => self.push_char(other),
                }
            }
            self.push_char('\'');
        } else {
            self.push_char('\'');
            for ch in value.chars() {
                if ch == '\'' {
                    self.push_char('\'');
                }
                self.push_char(ch);
            }
            self.push_char('\'');
        }
    }

    fn literal(&mut self, literal: &Literal) {
        match literal {
            Literal::String(value) => self.string_literal(value),
            Literal::Number(value) => self.push(value),
            Literal::Boolean(true) => self.kw("TRUE"),
            Literal::Boolean(false) => self.kw("FALSE"),
            Literal::Null => self.kw("NULL"),
            Literal::BitString(value) => {
                self.push("B'");
                self.push(value);
                self.push_char('\'');
            }
            Literal::HexString(value) => {
                self.push("X'");
                self.push(value);
                self.push_char('\'');
            }
        }
    }

    fn type_name(&mut self, type_name: &TypeName) {
        for (index, word) in type_name.words.iter().enumerate() {
            if index > 0 {
                self.space();
            }
            if self.needs_quotes_chars(word) {
                self.quoted_ident(word);
            } else {
                self.push(word);
            }
        }
        if !type_name.modifiers.is_empty() {
            self.push_char('(');
            for (index, modifier) in type_name.modifiers.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.expr(modifier);
            }
            self.push_char(')');
        }
        for dim in &type_name.array_dims {
            self.push_char('[');
            if let Some(bound) = dim {
                self.expr(bound);
            }
            self.push_char(']');
        }
    }

    // -- expressions -------------------------------------------------------

    fn expr_list(&mut self, exprs: &[Expr]) {
        for (index, expr) in exprs.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.expr(expr);
        }
    }

    fn expr(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::JsonFunction(function) => self.json_function(function),
            ExprKind::JsonTable(table) => self.json_table(table),
            ExprKind::ColumnRef(column) => {
                for (index, part) in column.parts.iter().enumerate() {
                    if index > 0 {
                        self.push_char('.');
                    }
                    self.ident(part);
                }
            }
            ExprKind::Literal(literal) => self.literal(literal),
            ExprKind::Parameter(index) => {
                self.push_char('$');
                self.push(&index.to_string());
            }
            ExprKind::Unary { op, expr } => match op {
                UnaryOp::Not => {
                    self.kw("NOT");
                    self.space();
                    self.expr(expr);
                }
                UnaryOp::Plus => {
                    self.push_char('+');
                    self.expr(expr);
                }
                UnaryOp::Minus => {
                    self.push_char('-');
                    self.expr(expr);
                }
            },
            ExprKind::Binary { op, left, right } => {
                self.expr(left);
                self.space();
                self.binary_op(op);
                self.space();
                self.expr(right);
            }
            ExprKind::IsNull { expr, negated } => {
                self.expr(expr);
                self.space();
                self.kw("IS");
                self.space();
                if *negated {
                    self.kw("NOT");
                    self.space();
                }
                self.kw("NULL");
            }
            ExprKind::IsBool {
                expr,
                value,
                negated,
            } => {
                self.expr(expr);
                self.space();
                self.kw("IS");
                self.space();
                if *negated {
                    self.kw("NOT");
                    self.space();
                }
                match value {
                    Some(true) => self.kw("TRUE"),
                    Some(false) => self.kw("FALSE"),
                    None => self.kw("UNKNOWN"),
                }
            }
            ExprKind::IsDistinctFrom {
                left,
                right,
                negated,
            } => {
                self.expr(left);
                self.space();
                self.kw("IS");
                self.space();
                if *negated {
                    self.kw("NOT");
                    self.space();
                }
                self.kw("DISTINCT");
                self.space();
                self.kw("FROM");
                self.space();
                self.expr(right);
            }
            ExprKind::Between {
                expr,
                low,
                high,
                negated,
                symmetric,
            } => {
                self.expr(expr);
                self.space();
                if *negated {
                    self.kw("NOT");
                    self.space();
                }
                self.kw("BETWEEN");
                self.space();
                if *symmetric {
                    self.kw("SYMMETRIC");
                    self.space();
                }
                self.expr(low);
                self.space();
                self.kw("AND");
                self.space();
                self.expr(high);
            }
            ExprKind::InList {
                expr,
                list,
                negated,
            } => {
                self.expr(expr);
                self.space();
                if *negated {
                    self.kw("NOT");
                    self.space();
                }
                self.kw("IN");
                self.space();
                self.push_char('(');
                self.expr_list(list);
                self.push_char(')');
            }
            ExprKind::InSubquery {
                expr,
                subquery,
                negated,
            } => {
                self.expr(expr);
                self.space();
                if *negated {
                    self.kw("NOT");
                    self.space();
                }
                self.kw("IN");
                self.space();
                self.push_char('(');
                self.push(&self.compact_select_text(subquery));
                self.push_char(')');
            }
            ExprKind::Like {
                expr,
                pattern,
                escape,
                case_insensitive,
                negated,
            } => {
                self.expr(expr);
                self.space();
                if *negated {
                    self.kw("NOT");
                    self.space();
                }
                if *case_insensitive {
                    self.kw("ILIKE");
                } else {
                    self.kw("LIKE");
                }
                self.space();
                self.expr(pattern);
                if let Some(escape) = escape {
                    self.space();
                    self.kw("ESCAPE");
                    self.space();
                    self.expr(escape);
                }
            }
            ExprKind::Case(case) => self.case_expr(case),
            ExprKind::Cast { expr, type_name } => {
                self.expr(expr);
                self.push("::");
                self.type_name(type_name);
            }
            ExprKind::Subscript {
                expr,
                lower,
                upper,
                is_slice,
            } => {
                self.expr(expr);
                self.push_char('[');
                if let Some(lower) = lower {
                    self.expr(lower);
                }
                if *is_slice {
                    self.push_char(':');
                    if let Some(upper) = upper {
                        self.expr(upper);
                    }
                }
                self.push_char(']');
            }
            ExprKind::FieldAccess { expr, field } => {
                self.expr(expr);
                self.push_char('.');
                self.ident(field);
            }
            ExprKind::Function(call) => self.function_call(call),
            ExprKind::Coalesce(args) => {
                self.kw("COALESCE");
                self.push_char('(');
                self.expr_list(args);
                self.push_char(')');
            }
            ExprKind::NullIf { left, right } => {
                self.kw("NULLIF");
                self.push_char('(');
                self.expr(left);
                self.push(", ");
                self.expr(right);
                self.push_char(')');
            }
            ExprKind::Greatest(args) => {
                self.kw("GREATEST");
                self.push_char('(');
                self.expr_list(args);
                self.push_char(')');
            }
            ExprKind::Least(args) => {
                self.kw("LEAST");
                self.push_char('(');
                self.expr_list(args);
                self.push_char(')');
            }
            ExprKind::Array(elements) => {
                self.kw("ARRAY");
                self.push_char('[');
                self.expr_list(elements);
                self.push_char(']');
            }
            ExprKind::ArraySubquery(query) => {
                self.kw("ARRAY");
                self.push_char('(');
                self.push(&self.compact_select_text(query));
                self.push_char(')');
            }
            ExprKind::Row(items) => {
                self.kw("ROW");
                self.push_char('(');
                self.expr_list(items);
                self.push_char(')');
            }
            ExprKind::Subquery(query) => {
                self.push_char('(');
                self.push(&self.compact_select_text(query));
                self.push_char(')');
            }
            ExprKind::Exists(query) => {
                self.kw("EXISTS");
                self.space();
                self.push_char('(');
                self.push(&self.compact_select_text(query));
                self.push_char(')');
            }
            ExprKind::AnyAll(any_all) => {
                self.expr(&any_all.left);
                self.space();
                self.binary_op(&any_all.op);
                self.space();
                match any_all.quantifier {
                    Quantifier::Any => self.kw("ANY"),
                    Quantifier::All => self.kw("ALL"),
                    Quantifier::Some => self.kw("SOME"),
                }
                self.space();
                self.push_char('(');
                match &any_all.right {
                    AnyAllRight::Array(expr) => self.expr(expr),
                    AnyAllRight::Subquery(query) => {
                        self.push(&self.compact_select_text(query));
                    }
                }
                self.push_char(')');
            }
            ExprKind::Nested(inner) => {
                self.push_char('(');
                self.expr(inner);
                self.push_char(')');
            }
            ExprKind::Interval(interval) => {
                self.kw("INTERVAL");
                if interval.fields.is_empty() {
                    if let Some(precision) = &interval.precision {
                        self.push_char('(');
                        self.expr(precision);
                        self.push_char(')');
                    }
                }
                self.space();
                self.string_literal(&interval.value);
                for field in &interval.fields {
                    self.space();
                    self.kw(field);
                }
                if !interval.fields.is_empty() {
                    if let Some(precision) = &interval.precision {
                        self.push_char('(');
                        self.expr(precision);
                        self.push_char(')');
                    }
                }
            }
            ExprKind::TypedLiteral(literal) => {
                for (index, word) in literal.type_name.words.iter().enumerate() {
                    if index > 0 {
                        self.space();
                    }
                    let text = match self.options.keyword_case {
                        KeywordCase::Upper => word.to_ascii_uppercase(),
                        KeywordCase::Lower => word.to_ascii_lowercase(),
                    };
                    self.push(&text);
                }
                self.space();
                self.string_literal(&literal.value);
            }
            ExprKind::Default => self.kw("DEFAULT"),
        }
    }

    fn binary_op(&mut self, op: &BinaryOp) {
        match op {
            BinaryOp::Or => self.kw("OR"),
            BinaryOp::And => self.kw("AND"),
            BinaryOp::Eq => self.push_char('='),
            BinaryOp::NotEq => self.push("<>"),
            BinaryOp::Lt => self.push_char('<'),
            BinaryOp::LtEq => self.push("<="),
            BinaryOp::Gt => self.push_char('>'),
            BinaryOp::GtEq => self.push(">="),
            BinaryOp::Add => self.push_char('+'),
            BinaryOp::Sub => self.push_char('-'),
            BinaryOp::Mul => self.push_char('*'),
            BinaryOp::Div => self.push_char('/'),
            BinaryOp::Mod => self.push_char('%'),
            BinaryOp::Exp => self.push_char('^'),
            BinaryOp::Like => self.kw("LIKE"),
            BinaryOp::NotLike => {
                self.kw("NOT");
                self.space();
                self.kw("LIKE");
            }
            BinaryOp::ILike => self.kw("ILIKE"),
            BinaryOp::NotILike => {
                self.kw("NOT");
                self.space();
                self.kw("ILIKE");
            }
            BinaryOp::Other(text) => self.push(text),
        }
    }

    fn case_expr(&mut self, case: &CaseExpr) {
        self.kw("CASE");
        if let Some(operand) = &case.operand {
            self.space();
            self.expr(operand);
        }
        for when in &case.whens {
            self.space();
            self.kw("WHEN");
            self.space();
            self.expr(&when.condition);
            self.space();
            self.kw("THEN");
            self.space();
            self.expr(&when.result);
        }
        if let Some(else_result) = &case.else_result {
            self.space();
            self.kw("ELSE");
            self.space();
            self.expr(else_result);
        }
        self.space();
        self.kw("END");
    }

    fn json_function(&mut self, function: &JsonFunction) {
        match function.kind {
            JsonFunctionKind::Exists => self.kw("JSON_EXISTS"),
            JsonFunctionKind::Value => self.kw("JSON_VALUE"),
            JsonFunctionKind::Query => self.kw("JSON_QUERY"),
        }
        self.push_char('(');
        self.expr(&function.context);
        self.push(", ");
        self.expr(&function.path);
        if let Some(returning) = &function.returning {
            self.space();
            self.kw("RETURNING");
            self.space();
            self.type_name(returning);
        }
        if function.format_json {
            self.space();
            self.kw("FORMAT");
            self.space();
            self.kw("JSON");
        }
        if let Some(on_empty) = &function.on_empty {
            self.space();
            self.json_behavior(on_empty);
            self.space();
            self.kw("ON");
            self.space();
            self.kw("EMPTY");
        }
        if let Some(on_error) = &function.on_error {
            self.space();
            self.json_behavior(on_error);
            self.space();
            self.kw("ON");
            self.space();
            self.kw("ERROR");
        }
        self.push_char(')');
    }

    fn json_table(&mut self, table: &JsonTableExpr) {
        self.kw("JSON_TABLE");
        self.push_char('(');
        self.expr(&table.context);
        self.push(", ");
        self.expr(&table.path);
        if !table.columns.is_empty() {
            self.space();
            self.kw("COLUMNS");
            self.space();
            self.push_char('(');
            for (index, column) in table.columns.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.json_table_column(column);
            }
            self.push_char(')');
        }
        if let Some(on_error) = &table.on_error {
            self.space();
            self.json_behavior(on_error);
            self.space();
            self.kw("ON");
            self.space();
            self.kw("ERROR");
        }
        self.push_char(')');
    }

    fn json_table_column(&mut self, column: &JsonTableColumn) {
        self.ident(&column.name);
        if column.ordinality {
            self.space();
            self.kw("FOR");
            self.space();
            self.kw("ORDINALITY");
            return;
        }
        if let Some(type_name) = &column.type_name {
            self.space();
            self.type_name(type_name);
        }
        if let Some(path) = &column.path {
            self.space();
            self.kw("PATH");
            self.space();
            self.expr(path);
        }
        if let Some(on_empty) = &column.on_empty {
            self.space();
            self.json_behavior(on_empty);
            self.space();
            self.kw("ON");
            self.space();
            self.kw("EMPTY");
        }
        if let Some(on_error) = &column.on_error {
            self.space();
            self.json_behavior(on_error);
            self.space();
            self.kw("ON");
            self.space();
            self.kw("ERROR");
        }
    }

    fn json_behavior(&mut self, behavior: &JsonBehavior) {
        match behavior.kind {
            JsonBehaviorKind::Error => self.kw("ERROR"),
            JsonBehaviorKind::Null => self.kw("NULL"),
            JsonBehaviorKind::Default => {
                self.kw("DEFAULT");
                if let Some(expr) = &behavior.expr {
                    self.space();
                    self.expr(expr);
                }
            }
            JsonBehaviorKind::Empty => self.kw("EMPTY"),
            JsonBehaviorKind::EmptyArray => {
                self.kw("EMPTY");
                self.space();
                self.kw("ARRAY");
            }
            JsonBehaviorKind::EmptyObject => {
                self.kw("EMPTY");
                self.space();
                self.kw("OBJECT");
            }
            JsonBehaviorKind::True => self.kw("TRUE"),
            JsonBehaviorKind::False => self.kw("FALSE"),
            JsonBehaviorKind::Unknown => self.kw("UNKNOWN"),
        }
    }

    fn function_call(&mut self, call: &FunctionCall) {
        self.object_name(&call.name);
        self.push_char('(');
        if call.star {
            if call.distinct {
                self.kw("DISTINCT");
                self.space();
            }
            self.push_char('*');
        } else {
            if call.distinct {
                self.kw("DISTINCT");
                self.space();
            }
            for (index, arg) in call.args.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                match arg {
                    FunctionArg::Expr(expr) => self.expr(expr),
                }
            }
            if !call.order_by.is_empty() {
                if !call.args.is_empty() {
                    self.space();
                }
                self.kw("ORDER");
                self.space();
                self.kw("BY");
                self.space();
                self.order_by_list(&call.order_by);
            }
        }
        self.push_char(')');
        if let Some(filter) = &call.filter {
            self.space();
            self.kw("FILTER");
            self.space();
            self.push_char('(');
            self.kw("WHERE");
            self.space();
            self.expr(filter);
            self.push_char(')');
        }
        if let Some(over) = &call.over {
            self.space();
            self.kw("OVER");
            self.space();
            match over.as_ref() {
                WindowRef::Named(name) => self.ident(name),
                WindowRef::Spec(spec) => {
                    self.push_char('(');
                    self.window_spec(spec);
                    self.push_char(')');
                }
            }
        }
    }

    fn window_spec(&mut self, spec: &WindowSpec) {
        let mut first = true;
        if let Some(base) = &spec.base {
            self.ident(base);
            first = false;
        }
        if !spec.partition_by.is_empty() {
            if !first {
                self.space();
            }
            self.kw("PARTITION");
            self.space();
            self.kw("BY");
            self.space();
            self.expr_list(&spec.partition_by);
            first = false;
        }
        if !spec.order_by.is_empty() {
            if !first {
                self.space();
            }
            self.kw("ORDER");
            self.space();
            self.kw("BY");
            self.space();
            self.order_by_list(&spec.order_by);
            first = false;
        }
        if let Some(frame) = &spec.frame {
            if !first {
                self.space();
            }
            self.window_frame(frame);
        }
    }

    fn window_frame(&mut self, frame: &WindowFrame) {
        match frame.mode {
            FrameMode::Rows => self.kw("ROWS"),
            FrameMode::Range => self.kw("RANGE"),
            FrameMode::Groups => self.kw("GROUPS"),
        }
        self.space();
        if let Some(end) = &frame.end {
            self.kw("BETWEEN");
            self.space();
            self.frame_bound(&frame.start);
            self.space();
            self.kw("AND");
            self.space();
            self.frame_bound(end);
        } else {
            self.frame_bound(&frame.start);
        }
        if let Some(exclusion) = frame.exclusion {
            self.space();
            self.kw("EXCLUDE");
            self.space();
            match exclusion {
                FrameExclusion::CurrentRow => {
                    self.kw("CURRENT");
                    self.space();
                    self.kw("ROW");
                }
                FrameExclusion::Group => self.kw("GROUP"),
                FrameExclusion::Ties => self.kw("TIES"),
                FrameExclusion::NoOthers => {
                    self.kw("NO");
                    self.space();
                    self.kw("OTHERS");
                }
            }
        }
    }

    fn frame_bound(&mut self, bound: &FrameBound) {
        match bound {
            FrameBound::UnboundedPreceding => {
                self.kw("UNBOUNDED");
                self.space();
                self.kw("PRECEDING");
            }
            FrameBound::Preceding(expr) => {
                self.expr(expr);
                self.space();
                self.kw("PRECEDING");
            }
            FrameBound::CurrentRow => {
                self.kw("CURRENT");
                self.space();
                self.kw("ROW");
            }
            FrameBound::Following(expr) => {
                self.expr(expr);
                self.space();
                self.kw("FOLLOWING");
            }
            FrameBound::UnboundedFollowing => {
                self.kw("UNBOUNDED");
                self.space();
                self.kw("FOLLOWING");
            }
        }
    }

    fn order_by_list(&mut self, items: &[OrderByItem]) {
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.expr(&item.expr);
            if let Some(using) = &item.using {
                self.space();
                self.kw("USING");
                self.space();
                self.push(using);
            } else if let Some(order) = item.order {
                self.space();
                match order {
                    SortOrder::Asc => self.kw("ASC"),
                    SortOrder::Desc => self.kw("DESC"),
                }
            }
            if let Some(nulls) = item.nulls {
                self.space();
                self.kw("NULLS");
                self.space();
                match nulls {
                    NullsOrder::First => self.kw("FIRST"),
                    NullsOrder::Last => self.kw("LAST"),
                }
            }
        }
    }

    // -- queries -----------------------------------------------------------

    fn select_stmt(&mut self, select: &SelectStmt) {
        let compact = self.compact_select_text(select);
        if self.options.max_line_width == usize::MAX
            || compact.chars().count() <= self.options.max_line_width
        {
            self.push(&compact);
        } else {
            self.select_stmt_inner(select, true);
        }
    }

    fn compact_select_text(&self, select: &SelectStmt) -> String {
        let mut deparser = Self::new(self.options.clone());
        deparser.options.max_line_width = usize::MAX;
        deparser.select_stmt_inner(select, false);
        deparser.out
    }

    fn compact_statement_text(&self, statement: &Statement) -> String {
        let mut deparser = Self::new(self.options.clone());
        deparser.options.max_line_width = usize::MAX;
        deparser.statement(statement);
        deparser.out
    }

    fn select_stmt_inner(&mut self, select: &SelectStmt, pretty: bool) {
        if let Some(with) = &select.with {
            self.with_clause(with);
            if pretty {
                self.newline();
            } else {
                self.space();
            }
        }
        self.select_body(&select.body, pretty);
        if !select.order_by.is_empty() {
            self.clause_start(pretty);
            self.kw("ORDER");
            self.space();
            self.kw("BY");
            self.space();
            self.order_by_list(&select.order_by);
        }
        if let Some(limit) = &select.limit {
            self.clause_start(pretty);
            self.kw("LIMIT");
            self.space();
            self.expr(limit);
        }
        if let Some(offset) = &select.offset {
            self.clause_start(pretty);
            self.kw("OFFSET");
            self.space();
            self.expr(offset);
        }
        if let Some(fetch) = &select.fetch {
            self.clause_start(pretty);
            self.fetch_clause(fetch);
        }
        for locking in &select.locking {
            self.clause_start(pretty);
            self.locking_clause(locking);
        }
    }

    fn clause_start(&mut self, pretty: bool) {
        if pretty {
            self.newline();
        } else {
            self.space();
        }
    }

    fn select_body(&mut self, body: &SelectBody, pretty: bool) {
        match body {
            SelectBody::Simple(select) => self.simple_select(select, pretty),
            SelectBody::SetOp(op) => {
                self.select_body(&op.left, pretty);
                if pretty {
                    self.newline();
                } else {
                    self.space();
                }
                match op.op {
                    SetOperator::Union => self.kw("UNION"),
                    SetOperator::Intersect => self.kw("INTERSECT"),
                    SetOperator::Except => self.kw("EXCEPT"),
                }
                if op.all {
                    self.space();
                    self.kw("ALL");
                }
                if pretty {
                    self.newline();
                } else {
                    self.space();
                }
                self.select_body(&op.right, pretty);
            }
            SelectBody::Nested(query) => {
                self.push_char('(');
                self.select_stmt_inner(query, false);
                self.push_char(')');
            }
        }
    }

    fn simple_select(&mut self, select: &SimpleSelect, pretty: bool) {
        self.kw("SELECT");
        if let Some(distinct) = &select.distinct {
            self.space();
            self.kw("DISTINCT");
            if let Some(on) = &distinct.on {
                self.space();
                self.kw("ON");
                self.space();
                self.push_char('(');
                self.expr_list(on);
                self.push_char(')');
            }
        }
        if pretty {
            if self.options.newline_before_select_list {
                self.newline();
                self.indent(1);
            } else {
                self.space();
            }
            for (index, item) in select.targets.iter().enumerate() {
                if index > 0 {
                    self.newline();
                    self.indent(1);
                }
                self.select_item(item);
                if index + 1 < select.targets.len() {
                    self.push_char(',');
                }
            }
        } else {
            self.space();
            for (index, item) in select.targets.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.select_item(item);
            }
        }
        if !select.from.is_empty() {
            self.clause_start(pretty);
            self.kw("FROM");
            self.space();
            self.deparse_from_list(&select.from, pretty);
        }
        if let Some(selection) = &select.selection {
            self.clause_start(pretty);
            self.kw("WHERE");
            self.space();
            self.expr(selection);
        }
        if !select.group_by.is_empty() {
            self.clause_start(pretty);
            self.kw("GROUP");
            self.space();
            self.kw("BY");
            self.space();
            for (index, item) in select.group_by.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.group_by_item(item);
            }
        }
        if let Some(having) = &select.having {
            self.clause_start(pretty);
            self.kw("HAVING");
            self.space();
            self.expr(having);
        }
        if !select.window.is_empty() {
            self.clause_start(pretty);
            self.kw("WINDOW");
            self.space();
            for (index, window) in select.window.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.ident(&window.name);
                self.space();
                self.kw("AS");
                self.space();
                self.push_char('(');
                self.window_spec(&window.spec);
                self.push_char(')');
            }
        }
    }

    fn group_by_item(&mut self, item: &GroupByItem) {
        match &item.kind {
            GroupByItemKind::Expr(expr) => self.expr(expr),
            GroupByItemKind::GroupingSets(items) => {
                self.kw("GROUPING");
                self.space();
                self.kw("SETS");
                self.space();
                self.group_by_items(items);
            }
            GroupByItemKind::Rollup(items) => {
                self.kw("ROLLUP");
                self.space();
                self.group_by_items(items);
            }
            GroupByItemKind::Cube(items) => {
                self.kw("CUBE");
                self.space();
                self.group_by_items(items);
            }
            GroupByItemKind::Empty => self.push("()"),
        }
    }

    fn group_by_items(&mut self, items: &[GroupByItem]) {
        self.push_char('(');
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.group_by_item(item);
        }
        self.push_char(')');
    }

    fn select_item(&mut self, item: &SelectItem) {
        match &item.kind {
            SelectItemKind::Expr(expr) => self.expr(expr),
            SelectItemKind::Wildcard { qualifier } => {
                if let Some(qualifier) = qualifier {
                    self.object_name(qualifier);
                    self.push_char('.');
                }
                self.push_char('*');
            }
        }
        if let Some(alias) = &item.alias {
            self.space();
            self.kw("AS");
            self.space();
            self.ident(alias);
        }
    }

    fn deparse_from_list(&mut self, items: &[FromItem], pretty: bool) {
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                self.push_char(',');
                if pretty {
                    self.newline();
                    self.indent(1);
                } else {
                    self.space();
                }
            }
            self.deparse_from_item(item, pretty);
        }
    }

    fn deparse_from_item(&mut self, item: &FromItem, pretty: bool) {
        self.deparse_from_relation(&item.relation);
        for join in &item.joins {
            if pretty {
                self.newline();
                self.indent(1);
            } else {
                self.space();
            }
            if join.natural {
                self.kw("NATURAL");
                self.space();
            }
            match join.kind {
                JoinKind::Inner => self.kw("JOIN"),
                JoinKind::Left => {
                    self.kw("LEFT");
                    self.space();
                    self.kw("JOIN");
                }
                JoinKind::Right => {
                    self.kw("RIGHT");
                    self.space();
                    self.kw("JOIN");
                }
                JoinKind::Full => {
                    self.kw("FULL");
                    self.space();
                    self.kw("JOIN");
                }
                JoinKind::Cross => {
                    self.kw("CROSS");
                    self.space();
                    self.kw("JOIN");
                }
            }
            self.space();
            self.deparse_from_relation(&join.relation);
            match &join.constraint {
                JoinConstraint::None => {}
                JoinConstraint::On(expr) => {
                    self.space();
                    self.kw("ON");
                    self.space();
                    self.expr(expr);
                }
                JoinConstraint::Using(columns) => {
                    self.space();
                    self.kw("USING");
                    self.space();
                    self.push_char('(');
                    self.ident_list(columns);
                    self.push_char(')');
                }
            }
        }
    }

    fn deparse_from_relation(&mut self, relation: &FromRelation) {
        match relation {
            FromRelation::Table { name, alias } => {
                self.object_name(name);
                if let Some(alias) = alias {
                    self.space();
                    self.alias(alias);
                }
            }
            FromRelation::Subquery {
                query,
                lateral,
                alias,
            } => {
                if *lateral {
                    self.kw("LATERAL");
                    self.space();
                }
                self.push_char('(');
                self.push(&self.compact_select_text(query));
                self.push_char(')');
                if let Some(alias) = alias {
                    self.space();
                    self.alias(alias);
                }
            }
        }
    }

    fn fetch_clause(&mut self, fetch: &FetchClause) {
        self.kw("FETCH");
        self.space();
        self.kw("FIRST");
        self.space();
        if let Some(count) = &fetch.count {
            self.expr(count);
            self.space();
        }
        if fetch.percent {
            self.kw("PERCENT");
            self.space();
        }
        self.kw("ROWS");
        self.space();
        if fetch.with_ties {
            self.kw("WITH");
            self.space();
            self.kw("TIES");
        } else {
            self.kw("ONLY");
        }
    }

    fn locking_clause(&mut self, locking: &LockingClause) {
        self.kw("FOR");
        self.space();
        match locking.strength {
            LockStrength::Update => self.kw("UPDATE"),
            LockStrength::NoKeyUpdate => {
                self.kw("NO");
                self.space();
                self.kw("KEY");
                self.space();
                self.kw("UPDATE");
            }
            LockStrength::Share => self.kw("SHARE"),
            LockStrength::KeyShare => {
                self.kw("KEY");
                self.space();
                self.kw("SHARE");
            }
        }
        if !locking.of.is_empty() {
            self.space();
            self.kw("OF");
            self.space();
            for (index, name) in locking.of.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.object_name(name);
            }
        }
        match locking.wait {
            LockWait::Default => {}
            LockWait::NoWait => {
                self.space();
                self.kw("NOWAIT");
            }
            LockWait::SkipLocked => {
                self.space();
                self.kw("SKIP");
                self.space();
                self.kw("LOCKED");
            }
        }
    }

    fn with_clause(&mut self, with: &WithClause) {
        self.kw("WITH");
        if with.recursive {
            self.space();
            self.kw("RECURSIVE");
        }
        self.space();
        for (index, cte) in with.ctes.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.ident(&cte.name);
            if !cte.columns.is_empty() {
                self.space();
                self.push_char('(');
                self.ident_list(&cte.columns);
                self.push_char(')');
            }
            self.space();
            self.kw("AS");
            self.space();
            match cte.materialized {
                Some(true) => {
                    self.kw("MATERIALIZED");
                    self.space();
                }
                Some(false) => {
                    self.kw("NOT");
                    self.space();
                    self.kw("MATERIALIZED");
                    self.space();
                }
                None => {}
            }
            self.push_char('(');
            self.push(&self.compact_statement_text(&cte.query));
            self.push_char(')');
        }
    }

    // -- statements --------------------------------------------------------

    fn statement(&mut self, statement: &Statement) {
        match statement {
            Statement::Select(select) => self.select_stmt(select),
            Statement::Insert(insert) => self.insert_stmt(insert),
            Statement::Update(update) => self.update_stmt(update),
            Statement::Delete(delete) => self.delete_stmt(delete),
            Statement::CreateTable(create) => self.create_table_stmt(create),
            Statement::CreateIndex(create) => self.create_index_stmt(create),
            Statement::Drop(drop) => self.drop_stmt(drop),
            Statement::AlterTable(alter) => self.alter_table_stmt(alter),
            Statement::Truncate(truncate) => self.truncate_stmt(truncate),
            Statement::Transaction(transaction) => self.transaction_stmt(transaction),
            Statement::Set(set) => self.set_stmt(set),
            Statement::Show(show) => self.show_stmt(show),
            Statement::Explain(explain) => self.explain_stmt(explain),
            Statement::Copy(copy) => self.copy_stmt(copy),
            Statement::Prepare(prepare) => self.prepare_stmt(prepare),
            Statement::Execute(execute) => self.execute_stmt(execute),
            Statement::Deallocate(deallocate) => self.deallocate_stmt(deallocate),
            Statement::Vacuum(vacuum) => self.vacuum_stmt(vacuum),
            Statement::Analyze(analyze) => self.analyze_stmt(analyze),
            Statement::Comment(comment) => self.comment_stmt(comment),
            Statement::Merge(merge) => self.merge_stmt(merge),
            Statement::Empty(_) => self.push_char(';'),
        }
    }

    fn dml_with(&mut self, with: &Option<WithClause>) {
        if let Some(with) = with {
            self.with_clause(with);
            self.space();
        }
    }

    fn insert_stmt(&mut self, insert: &InsertStmt) {
        self.dml_with(&insert.with);
        self.kw("INSERT");
        self.space();
        self.kw("INTO");
        self.space();
        self.object_name(&insert.table);
        if !insert.columns.is_empty() {
            self.space();
            self.push_char('(');
            self.ident_list(&insert.columns);
            self.push_char(')');
        }
        if let Some(overriding) = insert.overriding {
            self.space();
            self.overriding(overriding);
        }
        self.space();
        match &insert.source {
            InsertSource::Values(rows) => {
                self.kw("VALUES");
                self.space();
                for (index, row) in rows.iter().enumerate() {
                    if index > 0 {
                        self.push(", ");
                    }
                    self.push_char('(');
                    self.expr_list(row);
                    self.push_char(')');
                }
            }
            InsertSource::Select(query) => {
                self.push(&self.compact_select_text(query));
            }
            InsertSource::DefaultValues => {
                self.kw("DEFAULT");
                self.space();
                self.kw("VALUES");
            }
        }
        if let Some(conflict) = &insert.on_conflict {
            self.space();
            self.on_conflict(conflict);
        }
        if !insert.returning.is_empty() {
            self.space();
            self.kw("RETURNING");
            self.space();
            self.select_items(&insert.returning);
        }
    }

    fn on_conflict(&mut self, conflict: &OnConflict) {
        self.kw("ON");
        self.space();
        self.kw("CONFLICT");
        match &conflict.target {
            Some(ConflictTarget::Columns(columns)) => {
                self.space();
                self.push_char('(');
                self.ident_list(columns);
                self.push_char(')');
            }
            Some(ConflictTarget::Constraint(name)) => {
                self.space();
                self.kw("ON");
                self.space();
                self.kw("CONSTRAINT");
                self.space();
                self.ident(name);
            }
            None => {}
        }
        self.space();
        self.kw("DO");
        self.space();
        match &conflict.action {
            ConflictAction::DoNothing => self.kw("NOTHING"),
            ConflictAction::DoUpdate {
                assignments,
                where_clause,
            } => {
                self.kw("UPDATE");
                self.space();
                self.kw("SET");
                self.space();
                self.assignments(assignments);
                if let Some(where_clause) = where_clause {
                    self.space();
                    self.kw("WHERE");
                    self.space();
                    self.expr(where_clause);
                }
            }
        }
    }

    fn assignments(&mut self, assignments: &[Assignment]) {
        for (index, assignment) in assignments.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.ident_list(&assignment.target);
            self.space();
            self.push_char('=');
            self.space();
            self.expr(&assignment.value);
        }
    }

    fn update_stmt(&mut self, update: &UpdateStmt) {
        self.dml_with(&update.with);
        self.kw("UPDATE");
        self.space();
        self.object_name(&update.table);
        if let Some(alias) = &update.alias {
            self.space();
            self.kw("AS");
            self.space();
            self.ident(alias);
        }
        self.space();
        self.kw("SET");
        self.space();
        self.assignments(&update.assignments);
        if !update.from.is_empty() {
            self.space();
            self.kw("FROM");
            self.space();
            self.deparse_from_list(&update.from, false);
        }
        if let Some(selection) = &update.selection {
            self.space();
            self.kw("WHERE");
            self.space();
            self.expr(selection);
        }
        if !update.returning.is_empty() {
            self.space();
            self.kw("RETURNING");
            self.space();
            self.select_items(&update.returning);
        }
    }

    fn delete_stmt(&mut self, delete: &DeleteStmt) {
        self.dml_with(&delete.with);
        self.kw("DELETE");
        self.space();
        self.kw("FROM");
        self.space();
        self.object_name(&delete.table);
        if let Some(alias) = &delete.alias {
            self.space();
            self.kw("AS");
            self.space();
            self.ident(alias);
        }
        if !delete.using.is_empty() {
            self.space();
            self.kw("USING");
            self.space();
            self.deparse_from_list(&delete.using, false);
        }
        if let Some(selection) = &delete.selection {
            self.space();
            self.kw("WHERE");
            self.space();
            self.expr(selection);
        }
        if !delete.returning.is_empty() {
            self.space();
            self.kw("RETURNING");
            self.space();
            self.select_items(&delete.returning);
        }
    }

    fn merge_stmt(&mut self, merge: &MergeStmt) {
        self.dml_with(&merge.with);
        self.kw("MERGE");
        self.space();
        self.kw("INTO");
        self.space();
        self.object_name(&merge.target);
        if let Some(alias) = &merge.target_alias {
            self.space();
            self.kw("AS");
            self.space();
            self.ident(alias);
        }
        self.space();
        self.kw("USING");
        self.space();
        self.deparse_from_relation(&merge.source);
        self.space();
        self.kw("ON");
        self.space();
        self.expr(&merge.on);
        for when in &merge.whens {
            self.space();
            self.merge_when(when);
        }
        if !merge.returning.is_empty() {
            self.space();
            self.kw("RETURNING");
            self.space();
            self.select_items(&merge.returning);
        }
    }

    fn merge_when(&mut self, when: &MergeWhen) {
        self.kw("WHEN");
        self.space();
        if !when.matched {
            self.kw("NOT");
            self.space();
        }
        self.kw("MATCHED");
        if let Some(condition) = &when.condition {
            self.space();
            self.kw("AND");
            self.space();
            self.expr(condition);
        }
        self.space();
        self.kw("THEN");
        self.space();
        match &when.action {
            MergeAction::Update { assignments } => {
                self.kw("UPDATE");
                self.space();
                self.kw("SET");
                self.space();
                self.assignments(assignments);
            }
            MergeAction::Delete => self.kw("DELETE"),
            MergeAction::DoNothing => {
                self.kw("DO");
                self.space();
                self.kw("NOTHING");
            }
            MergeAction::Insert {
                columns,
                overriding,
                values,
            } => {
                self.kw("INSERT");
                if !columns.is_empty() {
                    self.space();
                    self.push_char('(');
                    self.ident_list(columns);
                    self.push_char(')');
                }
                if let Some(overriding) = overriding {
                    self.space();
                    self.overriding(*overriding);
                }
                self.space();
                self.kw("VALUES");
                self.space();
                self.push_char('(');
                self.expr_list(values);
                self.push_char(')');
            }
        }
    }

    fn overriding(&mut self, overriding: Overriding) {
        self.kw("OVERRIDING");
        self.space();
        match overriding {
            Overriding::System => self.kw("SYSTEM"),
            Overriding::User => self.kw("USER"),
        }
        self.space();
        self.kw("VALUE");
    }
    fn select_items(&mut self, items: &[SelectItem]) {
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.select_item(item);
        }
    }

    fn reference(&mut self, reference: &Reference) {
        self.kw("REFERENCES");
        self.space();
        self.object_name(&reference.table);
        if !reference.columns.is_empty() {
            self.space();
            self.push_char('(');
            self.ident_list(&reference.columns);
            self.push_char(')');
        }
        if let Some(action) = reference.on_delete {
            self.space();
            self.kw("ON");
            self.space();
            self.kw("DELETE");
            self.space();
            self.reference_action(action);
        }
        if let Some(action) = reference.on_update {
            self.space();
            self.kw("ON");
            self.space();
            self.kw("UPDATE");
            self.space();
            self.reference_action(action);
        }
    }

    fn reference_action(&mut self, action: ReferenceAction) {
        match action {
            ReferenceAction::Cascade => self.kw("CASCADE"),
            ReferenceAction::Restrict => self.kw("RESTRICT"),
            ReferenceAction::NoAction => {
                self.kw("NO");
                self.space();
                self.kw("ACTION");
            }
            ReferenceAction::SetNull => {
                self.kw("SET");
                self.space();
                self.kw("NULL");
            }
            ReferenceAction::SetDefault => {
                self.kw("SET");
                self.space();
                self.kw("DEFAULT");
            }
        }
    }

    fn column_def(&mut self, column: &ColumnDef) {
        self.ident(&column.name);
        self.space();
        self.type_name(&column.type_name);
        for constraint in &column.constraints {
            self.space();
            self.column_constraint(constraint);
        }
    }

    fn column_constraint(&mut self, constraint: &ColumnConstraint) {
        if let Some(name) = &constraint.name {
            self.kw("CONSTRAINT");
            self.space();
            self.ident(name);
            self.space();
        }
        match &constraint.kind {
            ColumnConstraintKind::NotNull => {
                self.kw("NOT");
                self.space();
                self.kw("NULL");
            }
            ColumnConstraintKind::Null => self.kw("NULL"),
            ColumnConstraintKind::PrimaryKey => {
                self.kw("PRIMARY");
                self.space();
                self.kw("KEY");
            }
            ColumnConstraintKind::Unique => self.kw("UNIQUE"),
            ColumnConstraintKind::Default(expr) => {
                self.kw("DEFAULT");
                self.space();
                self.expr(expr);
            }
            ColumnConstraintKind::Check(expr) => {
                self.kw("CHECK");
                self.space();
                self.push_char('(');
                self.expr(expr);
                self.push_char(')');
            }
            ColumnConstraintKind::References(reference) => self.reference(reference),
            ColumnConstraintKind::Collate(name) => {
                self.kw("COLLATE");
                self.space();
                self.object_name(name);
            }
        }
    }

    fn table_constraint(&mut self, constraint: &TableConstraint) {
        if let Some(name) = &constraint.name {
            self.kw("CONSTRAINT");
            self.space();
            self.ident(name);
            self.space();
        }
        match &constraint.kind {
            TableConstraintKind::PrimaryKey(columns) => {
                self.kw("PRIMARY");
                self.space();
                self.kw("KEY");
                self.space();
                self.push_char('(');
                self.ident_list(columns);
                self.push_char(')');
            }
            TableConstraintKind::Unique(columns) => {
                self.kw("UNIQUE");
                self.space();
                self.push_char('(');
                self.ident_list(columns);
                self.push_char(')');
            }
            TableConstraintKind::Check(expr) => {
                self.kw("CHECK");
                self.space();
                self.push_char('(');
                self.expr(expr);
                self.push_char(')');
            }
            TableConstraintKind::ForeignKey {
                columns,
                references,
            } => {
                self.kw("FOREIGN");
                self.space();
                self.kw("KEY");
                self.space();
                self.push_char('(');
                self.ident_list(columns);
                self.push_char(')');
                self.space();
                self.reference(references);
            }
        }
    }

    fn create_table_stmt(&mut self, create: &CreateTableStmt) {
        self.kw("CREATE");
        self.space();
        if create.temporary {
            self.kw("TEMP");
            self.space();
        }
        self.kw("TABLE");
        self.space();
        if create.if_not_exists {
            self.kw("IF");
            self.space();
            self.kw("NOT");
            self.space();
            self.kw("EXISTS");
            self.space();
        }
        self.object_name(&create.name);
        self.space();
        self.push_char('(');
        let mut first = true;
        for column in &create.columns {
            if !first {
                self.push(", ");
            }
            first = false;
            self.column_def(column);
        }
        for constraint in &create.constraints {
            if !first {
                self.push(", ");
            }
            first = false;
            self.table_constraint(constraint);
        }
        self.push_char(')');
        if let Some(using) = &create.using {
            self.space();
            self.kw("USING");
            self.space();
            self.ident(using);
        }
        if !create.storage_parameters.is_empty() {
            self.space();
            self.kw("WITH");
            self.space();
            self.push_char('(');
            for (index, parameter) in create.storage_parameters.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.ident(&parameter.name);
                self.space();
                self.push_char('=');
                self.space();
                self.loose_value(&parameter.value);
            }
            self.push_char(')');
        }
        if let Some(tablespace) = &create.tablespace {
            self.space();
            self.kw("TABLESPACE");
            self.space();
            self.object_name(tablespace);
        }
        if let Some(partition) = &create.partition_by {
            self.space();
            self.kw("PARTITION");
            self.space();
            self.kw("BY");
            self.space();
            match partition.strategy {
                PartitionStrategy::Range => self.kw("RANGE"),
                PartitionStrategy::List => self.kw("LIST"),
                PartitionStrategy::Hash => self.kw("HASH"),
            }
            self.space();
            self.push_char('(');
            self.expr_list(&partition.columns);
            self.push_char(')');
        }
    }

    fn create_index_stmt(&mut self, create: &CreateIndexStmt) {
        self.kw("CREATE");
        self.space();
        if create.unique {
            self.kw("UNIQUE");
            self.space();
        }
        self.kw("INDEX");
        self.space();
        if create.concurrently {
            self.kw("CONCURRENTLY");
            self.space();
        }
        if create.if_not_exists {
            self.kw("IF");
            self.space();
            self.kw("NOT");
            self.space();
            self.kw("EXISTS");
            self.space();
        }
        if let Some(name) = &create.name {
            self.object_name(name);
            self.space();
        }
        self.kw("ON");
        self.space();
        self.object_name(&create.table);
        if let Some(method) = &create.method {
            self.space();
            self.kw("USING");
            self.space();
            self.ident(method);
        }
        self.space();
        self.push_char('(');
        for (index, column) in create.columns.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.expr(&column.expr);
            if let Some(collate) = &column.collate {
                self.space();
                self.kw("COLLATE");
                self.space();
                self.object_name(collate);
            }
            if let Some(order) = column.order {
                self.space();
                match order {
                    SortOrder::Asc => self.kw("ASC"),
                    SortOrder::Desc => self.kw("DESC"),
                }
            }
            if let Some(nulls) = column.nulls {
                self.space();
                self.kw("NULLS");
                self.space();
                match nulls {
                    NullsOrder::First => self.kw("FIRST"),
                    NullsOrder::Last => self.kw("LAST"),
                }
            }
        }
        self.push_char(')');
        if let Some(where_clause) = &create.where_clause {
            self.space();
            self.kw("WHERE");
            self.space();
            self.expr(where_clause);
        }
    }

    fn drop_stmt(&mut self, drop: &DropStmt) {
        self.kw("DROP");
        self.space();
        match drop.object_type {
            DropObjectType::Table => self.kw("TABLE"),
            DropObjectType::Index => self.kw("INDEX"),
            DropObjectType::View => self.kw("VIEW"),
            DropObjectType::Sequence => self.kw("SEQUENCE"),
            DropObjectType::Schema => self.kw("SCHEMA"),
            DropObjectType::Database => self.kw("DATABASE"),
            DropObjectType::Type => self.kw("TYPE"),
            DropObjectType::Function => self.kw("FUNCTION"),
        }
        self.space();
        if drop.if_exists {
            self.kw("IF");
            self.space();
            self.kw("EXISTS");
            self.space();
        }
        for (index, name) in drop.names.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.object_name(name);
        }
        if drop.cascade {
            self.space();
            self.kw("CASCADE");
        }
    }

    fn alter_table_stmt(&mut self, alter: &AlterTableStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("TABLE");
        self.space();
        if alter.if_exists {
            self.kw("IF");
            self.space();
            self.kw("EXISTS");
            self.space();
        }
        if alter.only {
            self.kw("ONLY");
            self.space();
        }
        self.object_name(&alter.table);
        self.space();
        for (index, action) in alter.actions.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            match action {
                AlterTableAction::AddColumn {
                    if_not_exists,
                    column,
                } => {
                    self.kw("ADD");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    if *if_not_exists {
                        self.kw("IF");
                        self.space();
                        self.kw("NOT");
                        self.space();
                        self.kw("EXISTS");
                        self.space();
                    }
                    self.column_def(column);
                }
                AlterTableAction::DropColumn { if_exists, name } => {
                    self.kw("DROP");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    if *if_exists {
                        self.kw("IF");
                        self.space();
                        self.kw("EXISTS");
                        self.space();
                    }
                    self.ident(name);
                }
                AlterTableAction::RenameTable(name) => {
                    self.kw("RENAME");
                    self.space();
                    self.kw("TO");
                    self.space();
                    self.ident(name);
                }
                AlterTableAction::RenameColumn { old, new } => {
                    self.kw("RENAME");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(old);
                    self.space();
                    self.kw("TO");
                    self.space();
                    self.ident(new);
                }
            }
        }
    }

    fn truncate_stmt(&mut self, truncate: &TruncateStmt) {
        self.kw("TRUNCATE");
        self.space();
        self.kw("TABLE");
        self.space();
        for (index, table) in truncate.tables.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.object_name(table);
        }
        if let Some(restart) = truncate.restart_identity {
            self.space();
            if restart {
                self.kw("RESTART");
            } else {
                self.kw("CONTINUE");
            }
            self.space();
            self.kw("IDENTITY");
        }
        if truncate.cascade {
            self.space();
            self.kw("CASCADE");
        }
    }

    fn transaction_stmt(&mut self, transaction: &TransactionStmt) {
        match transaction.kind {
            TransactionKind::Begin => {
                self.kw("BEGIN");
                for mode in &transaction.modes {
                    self.space();
                    self.transaction_mode(mode);
                }
            }
            TransactionKind::Commit => self.kw("COMMIT"),
            TransactionKind::Rollback => self.kw("ROLLBACK"),
            TransactionKind::Savepoint => {
                self.kw("SAVEPOINT");
                self.space();
                if let Some(name) = &transaction.savepoint {
                    self.ident(name);
                }
            }
            TransactionKind::Release => {
                self.kw("RELEASE");
                self.space();
                self.kw("SAVEPOINT");
                self.space();
                if let Some(name) = &transaction.savepoint {
                    self.ident(name);
                }
            }
            TransactionKind::RollbackTo => {
                self.kw("ROLLBACK");
                self.space();
                self.kw("TO");
                self.space();
                self.kw("SAVEPOINT");
                self.space();
                if let Some(name) = &transaction.savepoint {
                    self.ident(name);
                }
            }
        }
    }

    fn transaction_mode(&mut self, mode: &TransactionMode) {
        match mode {
            TransactionMode::IsolationLevel(level) => {
                self.kw("ISOLATION");
                self.space();
                self.kw("LEVEL");
                self.space();
                match level {
                    IsolationLevel::ReadUncommitted => {
                        self.kw("READ");
                        self.space();
                        self.kw("UNCOMMITTED");
                    }
                    IsolationLevel::ReadCommitted => {
                        self.kw("READ");
                        self.space();
                        self.kw("COMMITTED");
                    }
                    IsolationLevel::RepeatableRead => {
                        self.kw("REPEATABLE");
                        self.space();
                        self.kw("READ");
                    }
                    IsolationLevel::Serializable => self.kw("SERIALIZABLE"),
                }
            }
            TransactionMode::ReadOnly => {
                self.kw("READ");
                self.space();
                self.kw("ONLY");
            }
            TransactionMode::ReadWrite => {
                self.kw("READ");
                self.space();
                self.kw("WRITE");
            }
            TransactionMode::Deferrable => self.kw("DEFERRABLE"),
            TransactionMode::NotDeferrable => {
                self.kw("NOT");
                self.space();
                self.kw("DEFERRABLE");
            }
        }
    }

    fn set_stmt(&mut self, set: &SetStmt) {
        self.kw("SET");
        self.space();
        if set.local {
            self.kw("LOCAL");
            self.space();
        }
        self.spaced_word_name(&set.name);
        self.space();
        self.kw("TO");
        self.space();
        match &set.value {
            SetValue::Default => self.kw("DEFAULT"),
            SetValue::FromCurrent => {
                self.kw("FROM");
                self.space();
                self.kw("CURRENT");
            }
            SetValue::Values(values) => {
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        self.push(", ");
                    }
                    self.loose_value(value);
                }
            }
        }
    }

    fn loose_value(&mut self, expr: &Expr) {
        if let ExprKind::ColumnRef(column) = &expr.kind {
            if column.parts.len() == 1 && !column.parts[0].quoted {
                let value = &column.parts[0].value;
                if value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    self.push(value);
                    return;
                }
            }
        }
        self.expr(expr);
    }

    fn show_stmt(&mut self, show: &ShowStmt) {
        self.kw("SHOW");
        self.space();
        match &show.target {
            ShowTarget::All => self.kw("ALL"),
            ShowTarget::Name(name) => self.spaced_word_name(name),
        }
    }

    fn explain_stmt(&mut self, explain: &ExplainStmt) {
        self.kw("EXPLAIN");
        self.space();
        if !explain.options.is_empty() {
            self.push_char('(');
            for (index, option) in explain.options.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.push(&option.name);
                if let Some(value) = &option.value {
                    self.space();
                    self.raw_option_value(value);
                }
            }
            self.push_char(')');
            self.space();
        }
        let option_has = |name: &str| explain.options.iter().any(|option| option.name == name);
        if explain.analyze && !option_has("ANALYZE") {
            self.kw("ANALYZE");
            self.space();
        }
        if explain.verbose && !option_has("VERBOSE") {
            self.kw("VERBOSE");
            self.space();
        }
        self.statement(&explain.statement);
    }

    fn raw_option_value(&mut self, value: &str) {
        if !value.is_empty()
            && value
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            self.push(value);
        } else {
            self.string_literal(value);
        }
    }

    fn option_word(&mut self, word: &str) {
        let bare = !word.is_empty()
            && !word.starts_with(|c: char| c.is_ascii_digit())
            && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if bare {
            self.push(word);
        } else {
            self.quoted_ident(word);
        }
    }

    fn copy_stmt(&mut self, copy: &CopyStmt) {
        self.kw("COPY");
        self.space();
        if let Some(query) = &copy.query {
            self.push_char('(');
            self.push(&self.compact_select_text(query));
            self.push_char(')');
        } else if let Some(table) = &copy.table {
            self.object_name(table);
        }
        if !copy.columns.is_empty() {
            self.space();
            self.push_char('(');
            self.ident_list(&copy.columns);
            self.push_char(')');
        }
        self.space();
        match copy.direction {
            CopyDirection::From => self.kw("FROM"),
            CopyDirection::To => self.kw("TO"),
        }
        self.space();
        match &copy.target {
            CopyTarget::Stdin => self.kw("STDIN"),
            CopyTarget::Stdout => self.kw("STDOUT"),
            CopyTarget::File(name) => self.string_literal(name),
            CopyTarget::Program(command) => {
                self.kw("PROGRAM");
                self.space();
                self.string_literal(command);
            }
        }
        if !copy.options.is_empty() {
            self.space();
            self.kw("WITH");
            self.space();
            self.push_char('(');
            for (index, option) in copy.options.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.push(&option.name);
                if let Some(value) = &option.value {
                    self.space();
                    match value {
                        CopyOptionValue::Word(word) => self.option_word(word),
                        CopyOptionValue::Number(word) => self.push(word),
                        CopyOptionValue::String(text) => self.string_literal(text),
                        CopyOptionValue::Star => self.push_char('*'),
                        CopyOptionValue::Columns(columns) => {
                            self.push_char('(');
                            self.ident_list(columns);
                            self.push_char(')');
                        }
                    }
                }
            }
            self.push_char(')');
        }
    }

    fn prepare_stmt(&mut self, prepare: &PrepareStmt) {
        self.kw("PREPARE");
        self.space();
        self.ident(&prepare.name);
        if !prepare.param_types.is_empty() {
            self.space();
            self.push_char('(');
            for (index, type_name) in prepare.param_types.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.type_name(type_name);
            }
            self.push_char(')');
        }
        self.space();
        self.kw("AS");
        self.space();
        self.statement(&prepare.statement);
    }

    fn execute_stmt(&mut self, execute: &ExecuteStmt) {
        self.kw("EXECUTE");
        self.space();
        self.ident(&execute.name);
        if !execute.params.is_empty() {
            self.space();
            self.push_char('(');
            self.expr_list(&execute.params);
            self.push_char(')');
        }
    }

    fn deallocate_stmt(&mut self, deallocate: &DeallocateStmt) {
        self.kw("DEALLOCATE");
        self.space();
        match &deallocate.target {
            DeallocateTarget::All => self.kw("ALL"),
            DeallocateTarget::Name(name) => self.ident(name),
        }
    }

    fn vacuum_stmt(&mut self, vacuum: &VacuumStmt) {
        self.kw("VACUUM");
        for (flag, word) in [
            (vacuum.full, "FULL"),
            (vacuum.freeze, "FREEZE"),
            (vacuum.verbose, "VERBOSE"),
            (vacuum.analyze, "ANALYZE"),
        ] {
            if flag {
                self.space();
                self.kw(word);
            }
        }
        if !vacuum.tables.is_empty() {
            self.space();
            self.vacuum_relations(&vacuum.tables);
        }
    }

    fn analyze_stmt(&mut self, analyze: &AnalyzeStmt) {
        self.kw("ANALYZE");
        if analyze.verbose {
            self.space();
            self.kw("VERBOSE");
        }
        if !analyze.tables.is_empty() {
            self.space();
            self.vacuum_relations(&analyze.tables);
        }
    }

    fn vacuum_relations(&mut self, relations: &[VacuumRelation]) {
        for (index, relation) in relations.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.object_name(&relation.table);
            if !relation.columns.is_empty() {
                self.space();
                self.push_char('(');
                self.ident_list(&relation.columns);
                self.push_char(')');
            }
        }
    }

    fn comment_stmt(&mut self, comment: &CommentStmt) {
        self.kw("COMMENT");
        self.space();
        self.kw("ON");
        self.space();
        self.push(&comment.object_type);
        self.space();
        self.dotted_word_name(&comment.object);
        self.space();
        self.kw("IS");
        self.space();
        match &comment.comment {
            Some(text) => self.string_literal(text),
            None => self.kw("NULL"),
        }
    }
}
