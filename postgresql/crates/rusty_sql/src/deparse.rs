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

/// Deparses one expression with default options.
#[must_use]
pub fn deparse_expr(expr: &Expr) -> String {
    let mut deparser = Deparser::new(DeparseOptions::default());
    deparser.expr(expr);
    deparser.out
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
            Statement::Copy(copy) if copy.data.is_some() => {
                deparse_statement_with(statement, options)
            }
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

    /// Emits a datetime value keyword with its optional precision modifier.
    fn datetime_value(&mut self, keyword: &str, precision: Option<u32>) {
        self.kw(keyword);
        if let Some(precision) = precision {
            self.push_char('(');
            self.push(&precision.to_string());
            self.push_char(')');
        }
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

    fn word_object_name(&mut self, name: &ObjectName) {
        for (index, part) in name.parts.iter().enumerate() {
            if index > 0 {
                self.push_char('.');
            }
            self.bare_word(part);
        }
    }

    fn alias(&mut self, alias: &Alias) {
        self.push("AS");
        if !alias.name.value.is_empty() {
            self.space();
            self.ident(&alias.name);
        }
        if !alias.columns.is_empty() {
            self.space();
            self.push_char('(');
            for (index, column) in alias.columns.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.ident(column);
                if let Some(type_name) = alias.column_types.get(index).and_then(Option::as_ref) {
                    self.space();
                    self.type_name(type_name);
                }
            }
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
        self.type_name_inner(type_name, false);
    }

    fn type_name_inner(&mut self, type_name: &TypeName, typed_literal: bool) {
        let timezone_suffix = matches!(
            type_name.words.as_slice(),
            [name, qualifier, time, zone]
                if (name.eq_ignore_ascii_case("time") || name.eq_ignore_ascii_case("timestamp"))
                    && (qualifier.eq_ignore_ascii_case("with")
                        || qualifier.eq_ignore_ascii_case("without"))
                    && time.eq_ignore_ascii_case("time")
                    && zone.eq_ignore_ascii_case("zone")
        );
        for (index, word) in type_name.words.iter().enumerate() {
            if index > 0 {
                self.space();
            }
            if typed_literal {
                self.kw(word);
            } else if word.contains('.') {
                for (part_index, part) in word.split('.').enumerate() {
                    if part_index > 0 {
                        self.push_char('.');
                    }
                    if self.needs_quotes_chars(part) {
                        self.quoted_ident(part);
                    } else {
                        self.push(part);
                    }
                }
            } else if self.needs_quotes_chars(word) {
                self.quoted_ident(word);
            } else {
                self.push(word);
            }
            if timezone_suffix && index == 0 {
                self.type_modifiers(&type_name.modifiers);
            }
        }
        if !timezone_suffix {
            self.type_modifiers(&type_name.modifiers);
        }
        for dim in &type_name.array_dims {
            self.push_char('[');
            if let Some(bound) = dim {
                self.expr(bound);
            }
            self.push_char(']');
        }
    }

    fn type_modifiers(&mut self, modifiers: &[Expr]) {
        if !modifiers.is_empty() {
            self.push_char('(');
            for (index, modifier) in modifiers.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.expr(modifier);
            }
            self.push_char(')');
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
            ExprKind::CurrentDate => self.kw("CURRENT_DATE"),
            ExprKind::CurrentTime(precision) => self.datetime_value("CURRENT_TIME", *precision),
            ExprKind::CurrentTimestamp(precision) => {
                self.datetime_value("CURRENT_TIMESTAMP", *precision);
            }
            ExprKind::LocalTime(precision) => self.datetime_value("LOCALTIME", *precision),
            ExprKind::LocalTimestamp(precision) => {
                self.datetime_value("LOCALTIMESTAMP", *precision);
            }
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
                UnaryOp::Other(op) => {
                    self.push(op);
                    self.space();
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
            ExprKind::IsJson {
                expr,
                negated,
                item_type,
                unique_keys,
            } => {
                self.expr(expr);
                self.space();
                self.kw("IS");
                self.space();
                if *negated {
                    self.kw("NOT");
                    self.space();
                }
                self.kw("JSON");
                if let Some(item_type) = item_type {
                    self.space();
                    match item_type {
                        JsonItemType::Value => self.kw("VALUE"),
                        JsonItemType::Array => self.kw("ARRAY"),
                        JsonItemType::Object => self.kw("OBJECT"),
                        JsonItemType::Scalar => self.kw("SCALAR"),
                    }
                }
                if *unique_keys {
                    self.space();
                    self.kw("WITH");
                    self.space();
                    self.kw("UNIQUE");
                    self.space();
                    self.kw("KEYS");
                }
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
                similar,
                negated,
            } => {
                self.expr(expr);
                self.space();
                if *negated {
                    self.kw("NOT");
                    self.space();
                }
                if *similar {
                    self.kw("SIMILAR");
                    self.space();
                    self.kw("TO");
                } else if *case_insensitive {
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
            ExprKind::Collate { expr, collation } => {
                self.expr(expr);
                self.space();
                self.kw("COLLATE");
                self.space();
                self.object_name(collation);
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
            ExprKind::Grouping(args) => {
                self.kw("GROUPING");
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
                self.type_name_inner(&literal.type_name, true);
                self.space();
                self.string_literal(&literal.value);
            }
            ExprKind::Default => self.kw("DEFAULT"),
            ExprKind::Error => self.push("<error>"),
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
            BinaryOp::SimilarTo => {
                self.kw("SIMILAR");
                self.space();
                self.kw("TO");
            }
            BinaryOp::NotSimilarTo => {
                self.kw("NOT");
                self.space();
                self.kw("SIMILAR");
                self.space();
                self.kw("TO");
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
        if call.name.parts.len() == 1
            && call.name.parts[0].value.eq_ignore_ascii_case("extract")
            && call.args.len() == 2
            && !call.distinct
            && !call.star
            && let FunctionArg::Expr(field) = &call.args[0]
            && let ExprKind::Literal(Literal::String(field_name)) = &field.kind
        {
            self.kw("EXTRACT");
            self.push_char('(');
            self.push(field_name);
            self.space();
            self.kw("FROM");
            self.space();
            self.expr(call.args[1].expr());
            self.push_char(')');
            return;
        }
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
                if call.variadic && index + 1 == call.args.len() {
                    self.kw("VARIADIC");
                    self.space();
                }
                match arg {
                    FunctionArg::Expr(expr) => self.expr(expr),
                    FunctionArg::Named { name, value } => {
                        self.ident(name);
                        self.space();
                        self.push_char('=');
                        self.push_char('>');
                        self.space();
                        self.expr(value);
                    }
                }
            }
            if !call.order_by.is_empty() && call.within_group.is_empty() {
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
        if !call.within_group.is_empty() {
            self.space();
            self.kw("WITHIN");
            self.space();
            self.kw("GROUP");
            self.space();
            self.push_char('(');
            self.kw("ORDER");
            self.space();
            self.kw("BY");
            self.space();
            self.order_by_list(&call.within_group);
            self.push_char(')');
        }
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
            SelectBody::Values { rows, .. } => {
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
        if let Some(into) = &select.into {
            self.clause_start(pretty);
            self.kw("INTO");
            self.space();
            if into.temporary {
                self.kw("TEMP");
                self.space();
            }
            self.object_name(&into.table);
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
            FromRelation::Table { name, alias, only } => {
                if *only {
                    self.kw("ONLY");
                    self.space();
                }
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
            FromRelation::Function {
                call,
                with_ordinality,
                lateral,
                alias,
            } => {
                if *lateral {
                    self.kw("LATERAL");
                    self.space();
                }
                self.expr(call);
                if *with_ordinality {
                    self.space();
                    self.kw("WITH");
                    self.space();
                    self.kw("ORDINALITY");
                }
                if let Some(alias) = alias {
                    self.space();
                    self.alias(alias);
                }
            }
            FromRelation::TableSample {
                relation,
                method,
                percent,
                repeatable,
                alias,
            } => {
                self.deparse_from_relation(relation);
                self.space();
                self.kw("TABLESAMPLE");
                self.space();
                self.ident(method);
                self.space();
                self.push_char('(');
                self.expr(percent);
                self.push_char(')');
                if let Some(repeatable) = repeatable {
                    self.space();
                    self.kw("REPEATABLE");
                    self.space();
                    self.push_char('(');
                    self.expr(repeatable);
                    self.push_char(')');
                }
                if let Some(alias) = alias {
                    self.space();
                    self.alias(alias);
                }
            }
            FromRelation::RowsFrom {
                functions,
                with_ordinality,
                lateral,
                alias,
            } => {
                if *lateral {
                    self.kw("LATERAL");
                    self.space();
                }
                self.kw("ROWS");
                self.space();
                self.kw("FROM");
                self.space();
                self.push_char('(');
                self.expr_list(functions);
                self.push_char(')');
                if *with_ordinality {
                    self.space();
                    self.kw("WITH");
                    self.space();
                    self.kw("ORDINALITY");
                }
                if let Some(alias) = alias {
                    self.space();
                    self.alias(alias);
                }
            }
            FromRelation::Join { item, alias } => {
                self.push_char('(');
                self.deparse_from_item(item, false);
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
            Statement::CreateTableAs(create) => self.create_table_as_stmt(create),
            Statement::CreateMaterializedView(create) => {
                self.create_materialized_view_stmt(create);
            }
            Statement::RefreshMaterializedView(stmt) => {
                self.refresh_materialized_view_stmt(stmt);
            }
            Statement::CreateExtension(create) => self.create_extension_stmt(create),
            Statement::AlterExtension(alter) => self.alter_extension_stmt(alter),
            Statement::CreateIndex(create) => self.create_index_stmt(create),
            Statement::Drop(drop) => self.drop_stmt(drop),
            Statement::AlterTable(alter) => self.alter_table_stmt(alter),
            Statement::Truncate(truncate) => self.truncate_stmt(truncate),
            Statement::Lock(lock) => self.lock_stmt(lock),
            Statement::Transaction(transaction) => self.transaction_stmt(transaction),
            Statement::Set(set) => self.set_stmt(set),
            Statement::Show(show) => self.show_stmt(show),
            Statement::Explain(explain) => self.explain_stmt(explain),
            Statement::Copy(copy) => self.copy_stmt(copy),
            Statement::Prepare(prepare) => self.prepare_stmt(prepare),
            Statement::PrepareTransaction(stmt) => {
                self.kw("PREPARE");
                self.space();
                self.kw("TRANSACTION");
                self.space();
                self.string_literal(&stmt.gid);
            }
            Statement::CommitPrepared(stmt) => {
                self.kw("COMMIT");
                self.space();
                self.kw("PREPARED");
                self.space();
                self.string_literal(&stmt.gid);
            }
            Statement::RollbackPrepared(stmt) => {
                self.kw("ROLLBACK");
                self.space();
                self.kw("PREPARED");
                self.space();
                self.string_literal(&stmt.gid);
            }
            Statement::Execute(execute) => self.execute_stmt(execute),
            Statement::Deallocate(deallocate) => self.deallocate_stmt(deallocate),
            Statement::Discard(discard) => self.discard_stmt(discard),
            Statement::Load(load) => self.load_stmt(load),
            Statement::Listen(listen) => self.listen_stmt(listen),
            Statement::Unlisten(unlisten) => self.unlisten_stmt(unlisten),
            Statement::Notify(notify) => self.notify_stmt(notify),
            Statement::Vacuum(vacuum) => self.vacuum_stmt(vacuum),
            Statement::Analyze(analyze) => self.analyze_stmt(analyze),
            Statement::Cluster(cluster) => self.cluster_stmt(cluster),
            Statement::Reindex(reindex) => self.reindex_stmt(reindex),
            Statement::Comment(comment) => self.comment_stmt(comment),
            Statement::Declare(declare) => self.declare_stmt(declare),
            Statement::Cursor(cursor) => self.cursor_stmt(cursor),
            Statement::Do(do_stmt) => self.do_stmt(do_stmt),
            Statement::Call(call) => self.call_stmt(call),
            Statement::Utility(utility) => self.push(&utility.text),
            Statement::CreateDatabase(create) => self.create_database_stmt(create),
            Statement::CreateTablespace(create) => self.create_tablespace_stmt(create),
            Statement::CreateForeignDataWrapper(create) => {
                self.create_foreign_data_wrapper_stmt(create);
            }
            Statement::Merge(merge) => self.merge_stmt(merge),
            Statement::CreateSequence(create) => self.create_sequence_stmt(create),
            Statement::CreateView(create) => self.create_view_stmt(create),
            Statement::CreateSchema(create) => self.create_schema_stmt(create),
            Statement::CreateRole(create) => self.create_role_stmt(create),
            Statement::Grant(grant) => self.grant_stmt(grant),
            Statement::AlterDefaultPrivileges(alter) => {
                self.alter_default_privileges_stmt(alter);
            }
            Statement::CreateDomain(create) => self.create_domain_stmt(create),
            Statement::AlterDomain(alter) => self.alter_domain_stmt(alter),
            Statement::CreateType(create) => self.create_type_stmt(create),
            Statement::CreateFunction(create) => self.create_function_stmt(create),
            Statement::CreateTrigger(create) => self.create_trigger_stmt(create),
            Statement::AlterSequence(alter) => self.alter_sequence_stmt(alter),
            Statement::CreatePublication(create) => self.create_publication_stmt(create),
            Statement::AlterPublication(alter) => self.alter_publication_stmt(alter),
            Statement::CreateSubscription(create) => self.create_subscription_stmt(create),
            Statement::AlterSubscription(alter) => self.alter_subscription_stmt(alter),
            Statement::CreateAggregate(create) => self.create_aggregate_stmt(create),
            Statement::CreateTextSearch(create) => self.create_text_search_stmt(create),
            Statement::AlterTextSearch(alter) => self.alter_text_search_stmt(alter),
            Statement::CreateStatistics(create) => self.create_statistics_stmt(create),
            Statement::AlterStatistics(alter) => self.alter_statistics_stmt(alter),
            Statement::CreateCast(create) => self.create_cast_stmt(create),
            Statement::CreateOperator(create) => self.create_operator_stmt(create),
            Statement::CreateOperatorClass(create) => self.create_operator_class_stmt(create),
            Statement::CreateOperatorFamily(create) => self.create_operator_family_stmt(create),
            Statement::CreatePolicy(create) => self.create_policy_stmt(create),
            Statement::AlterPolicy(alter) => self.alter_policy_stmt(alter),
            Statement::SecurityLabel(label) => self.security_label_stmt(label),
            Statement::ImportForeignSchema(import) => self.import_foreign_schema_stmt(import),
            Statement::CreateForeignTable(create) => self.create_foreign_table_stmt(create),
            Statement::AlterType(alter) => self.alter_type_stmt(alter),
            Statement::AlterRole(alter) => self.alter_role_stmt(alter),
            Statement::AlterDatabase(alter) => self.alter_database_stmt(alter),
            Statement::AlterTablespace(alter) => self.alter_tablespace_stmt(alter),
            Statement::AlterSchema(alter) => self.alter_schema_stmt(alter),
            Statement::CreateServer(create) => self.create_server_stmt(create),
            Statement::AlterServer(alter) => self.alter_server_stmt(alter),
            Statement::CreateUserMapping(create) => self.create_user_mapping_stmt(create),
            Statement::AlterUserMapping(alter) => self.alter_user_mapping_stmt(alter),
            Statement::CreateAccessMethod(create) => self.create_access_method_stmt(create),
            Statement::CreateCollation(create) => self.create_collation_stmt(create),
            Statement::AlterCollation(alter) => self.alter_collation_stmt(alter),
            Statement::CreateConversion(create) => self.create_conversion_stmt(create),
            Statement::CreateLanguage(create) => self.create_language_stmt(create),
            Statement::CreateTransform(create) => self.create_transform_stmt(create),
            Statement::CreateEventTrigger(create) => self.create_event_trigger_stmt(create),
            Statement::AlterEventTrigger(alter) => self.alter_event_trigger_stmt(alter),
            Statement::AlterSystem(alter) => self.alter_system_stmt(alter),
            Statement::Error(_) => {}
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
        if let Some(alias) = &insert.alias {
            self.space();
            self.kw("AS");
            self.space();
            self.ident(alias);
        }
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
            Some(ConflictTarget::Expressions(items)) => {
                self.space();
                self.push_char('(');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        self.push(", ");
                    }
                    self.expr(&item.expr);
                    if let Some(opclass) = &item.opclass {
                        self.space();
                        self.object_name(opclass);
                    }
                }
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
        if let Some(target_where) = &conflict.target_where {
            self.space();
            self.kw("WHERE");
            self.space();
            self.expr(target_where);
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
            for subscript in &assignment.subscripts {
                self.push_char('[');
                if let Some(lower) = &subscript.lower {
                    self.expr(lower);
                }
                if subscript.is_slice {
                    self.push_char(':');
                    if let Some(upper) = &subscript.upper {
                        self.expr(upper);
                    }
                }
                self.push_char(']');
            }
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
        if update.only {
            self.kw("ONLY");
            self.space();
        }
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
        if delete.only {
            self.kw("ONLY");
            self.space();
        }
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
            ColumnConstraintKind::Identity { always } => {
                self.kw("GENERATED");
                self.space();
                if *always {
                    self.kw("ALWAYS");
                } else {
                    self.kw("BY");
                    self.space();
                    self.kw("DEFAULT");
                }
                self.space();
                self.kw("AS");
                self.space();
                self.kw("IDENTITY");
            }
            ColumnConstraintKind::Generated { expr, stored } => {
                self.kw("GENERATED");
                self.space();
                self.kw("ALWAYS");
                self.space();
                self.kw("AS");
                self.space();
                self.push_char('(');
                self.expr(expr);
                self.push_char(')');
                self.space();
                self.kw(if *stored { "STORED" } else { "VIRTUAL" });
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
            TableConstraintKind::PrimaryKeyUsingIndex(index) => {
                self.kw("PRIMARY");
                self.space();
                self.kw("KEY");
                self.space();
                self.kw("USING");
                self.space();
                self.kw("INDEX");
                self.space();
                self.object_name(index);
            }
            TableConstraintKind::Unique(columns) => {
                self.kw("UNIQUE");
                self.space();
                self.push_char('(');
                self.ident_list(columns);
                self.push_char(')');
            }
            TableConstraintKind::UniqueUsingIndex(index) => {
                self.kw("UNIQUE");
                self.space();
                self.kw("USING");
                self.space();
                self.kw("INDEX");
                self.space();
                self.object_name(index);
            }
            TableConstraintKind::Check(expr) => {
                self.kw("CHECK");
                self.space();
                self.push_char('(');
                self.expr(expr);
                self.push_char(')');
            }
            TableConstraintKind::NotNull(column) => {
                self.kw("NOT");
                self.space();
                self.kw("NULL");
                self.space();
                self.ident(column);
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
            TableConstraintKind::Exclude(raw) => {
                self.push(raw);
            }
        }
    }

    fn create_sequence_stmt(&mut self, create: &CreateSequenceStmt) {
        self.kw("CREATE");
        self.space();
        if create.temporary {
            self.kw("TEMP");
            self.space();
        }
        self.kw("SEQUENCE");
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
        self.sequence_options(&create.options);
    }

    fn alter_sequence_stmt(&mut self, alter: &AlterSequenceStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("SEQUENCE");
        self.space();
        if alter.if_exists {
            self.kw("IF");
            self.space();
            self.kw("EXISTS");
            self.space();
        }
        self.object_name(&alter.name);
        self.sequence_options(&alter.options);
    }

    fn sequence_options(&mut self, options: &[SequenceOption]) {
        for option in options {
            self.space();
            match &option.kind {
                SequenceOptionKind::DataType(type_name) => {
                    self.kw("AS");
                    self.space();
                    self.type_name(type_name);
                }
                SequenceOptionKind::Increment(expr) => {
                    self.kw("INCREMENT");
                    self.space();
                    self.kw("BY");
                    self.space();
                    self.expr(expr);
                }
                SequenceOptionKind::MinValue(Some(expr)) => {
                    self.kw("MINVALUE");
                    self.space();
                    self.expr(expr);
                }
                SequenceOptionKind::MinValue(None) => {
                    self.kw("NO");
                    self.space();
                    self.kw("MINVALUE");
                }
                SequenceOptionKind::MaxValue(Some(expr)) => {
                    self.kw("MAXVALUE");
                    self.space();
                    self.expr(expr);
                }
                SequenceOptionKind::MaxValue(None) => {
                    self.kw("NO");
                    self.space();
                    self.kw("MAXVALUE");
                }
                SequenceOptionKind::Start(expr) => {
                    self.kw("START");
                    self.space();
                    self.kw("WITH");
                    self.space();
                    self.expr(expr);
                }
                SequenceOptionKind::Cache(expr) => {
                    self.kw("CACHE");
                    self.space();
                    self.expr(expr);
                }
                SequenceOptionKind::Cycle(true) => self.kw("CYCLE"),
                SequenceOptionKind::Cycle(false) => {
                    self.kw("NO");
                    self.space();
                    self.kw("CYCLE");
                }
                SequenceOptionKind::OwnedBy(Some(name)) => {
                    self.kw("OWNED");
                    self.space();
                    self.kw("BY");
                    self.space();
                    self.object_name(name);
                }
                SequenceOptionKind::OwnedBy(None) => {
                    self.kw("OWNED");
                    self.space();
                    self.kw("BY");
                    self.space();
                    self.kw("NONE");
                }
                SequenceOptionKind::Restart(Some(expr)) => {
                    self.kw("RESTART");
                    self.space();
                    self.kw("WITH");
                    self.space();
                    self.expr(expr);
                }
                SequenceOptionKind::Restart(None) => self.kw("RESTART"),
            }
        }
    }

    fn create_view_stmt(&mut self, create: &CreateViewStmt) {
        self.kw("CREATE");
        self.space();
        if create.or_replace {
            self.kw("OR");
            self.space();
            self.kw("REPLACE");
            self.space();
        }
        if create.temporary {
            self.kw("TEMP");
            self.space();
        }
        self.kw("VIEW");
        self.space();
        self.object_name(&create.name);
        if !create.columns.is_empty() {
            self.space();
            self.push_char('(');
            self.ident_list(&create.columns);
            self.push_char(')');
        }
        self.space();
        self.kw("AS");
        self.space();
        self.select_stmt(&create.query);
        if let Some(option) = create.check_option {
            self.space();
            self.kw("WITH");
            self.space();
            match option {
                CheckOption::Cascaded => self.kw("CASCADED"),
                CheckOption::Local => self.kw("LOCAL"),
            }
            self.space();
            self.kw("CHECK");
            self.space();
            self.kw("OPTION");
        }
    }

    fn create_schema_stmt(&mut self, create: &CreateSchemaStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("SCHEMA");
        if create.if_not_exists {
            self.space();
            self.kw("IF");
            self.space();
            self.kw("NOT");
            self.space();
            self.kw("EXISTS");
        }
        if let Some(name) = &create.name {
            self.space();
            self.ident(name);
        }
        if let Some(authorization) = &create.authorization {
            self.space();
            self.kw("AUTHORIZATION");
            self.space();
            self.ident(authorization);
        }
        for element in &create.elements {
            self.space();
            self.statement(element);
        }
    }

    fn create_role_stmt(&mut self, create: &CreateRoleStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("ROLE");
        if create.if_not_exists {
            self.space();
            self.kw("IF");
            self.space();
            self.kw("NOT");
            self.space();
            self.kw("EXISTS");
        }
        self.space();
        self.ident(&create.name);
        for option in &create.options {
            self.space();
            self.push(&option.name);
            if let Some(value) = &option.value {
                self.space();
                self.raw_role_value(value);
            }
        }
    }

    fn alter_default_privileges_stmt(&mut self, alter: &AlterDefaultPrivilegesStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("DEFAULT");
        self.space();
        self.kw("PRIVILEGES");
        if !alter.for_roles.is_empty() {
            self.space();
            self.kw("FOR");
            self.space();
            self.kw("ROLE");
            self.space();
            self.role_specs(&alter.for_roles);
        }
        if !alter.schemas.is_empty() {
            self.space();
            self.kw("IN");
            self.space();
            self.kw("SCHEMA");
            self.space();
            self.object_names(&alter.schemas);
        }
        self.space();
        if alter.revoke {
            self.kw("REVOKE");
        } else {
            self.kw("GRANT");
        }
        if alter.revoke && alter.grant_option {
            self.space();
            self.kw("GRANT");
            self.space();
            self.kw("OPTION");
            self.space();
            self.kw("FOR");
        }
        self.space();
        for (index, privilege) in alter.privileges.iter().enumerate() {
            if index > 0 {
                self.push_char(',');
                self.space();
            }
            self.push(&privilege.name);
        }
        self.space();
        self.kw("ON");
        self.space();
        match alter.object_type {
            DefaultPrivilegeObjectType::Tables => self.kw("TABLES"),
            DefaultPrivilegeObjectType::Sequences => self.kw("SEQUENCES"),
            DefaultPrivilegeObjectType::Functions => self.kw("FUNCTIONS"),
            DefaultPrivilegeObjectType::Types => self.kw("TYPES"),
            DefaultPrivilegeObjectType::Schemas => self.kw("SCHEMAS"),
        }
        self.space();
        if alter.revoke {
            self.kw("FROM");
        } else {
            self.kw("TO");
        }
        self.space();
        self.role_specs(&alter.grantees);
        if !alter.revoke && alter.grant_option {
            self.space();
            self.kw("WITH");
            self.space();
            self.kw("GRANT");
            self.space();
            self.kw("OPTION");
        }
    }

    fn grant_stmt(&mut self, grant: &GrantStmt) {
        self.kw(if grant.revoke { "REVOKE" } else { "GRANT" });
        self.space();
        if grant.revoke {
            if grant.grant_option {
                self.kw("GRANT");
                self.space();
                self.kw("OPTION");
                self.space();
                self.kw("FOR");
                self.space();
            }
            if grant.admin_option {
                self.kw("ADMIN");
                self.space();
                self.kw("OPTION");
                self.space();
                self.kw("FOR");
                self.space();
            }
        }
        match &grant.target {
            GrantTarget::Roles(roles) => {
                self.role_specs(roles);
            }
            GrantTarget::Privileges {
                privileges,
                objects,
            } => {
                for (index, privilege) in privileges.iter().enumerate() {
                    if index > 0 {
                        self.push_char(',');
                        self.space();
                    }
                    self.push(&privilege.name);
                    if !privilege.columns.is_empty() {
                        self.push_char('(');
                        for (column_index, column) in privilege.columns.iter().enumerate() {
                            if column_index > 0 {
                                self.push_char(',');
                                self.space();
                            }
                            self.ident(column);
                        }
                        self.push_char(')');
                    }
                }
                self.space();
                self.kw("ON");
                self.space();
                match objects {
                    GrantObjects::Tables(names) => {
                        self.kw("TABLE");
                        self.space();
                        self.object_names(names);
                    }
                    GrantObjects::Sequences(names) => {
                        self.kw("SEQUENCE");
                        self.space();
                        self.object_names(names);
                    }
                    GrantObjects::Schemas(names) => {
                        self.kw("SCHEMA");
                        self.space();
                        self.object_names(names);
                    }
                    GrantObjects::Databases(names) => {
                        self.kw("DATABASE");
                        self.space();
                        self.object_names(names);
                    }
                    GrantObjects::Functions(names) => {
                        self.kw("FUNCTION");
                        self.space();
                        self.object_names(names);
                    }
                    GrantObjects::Types(names) => {
                        self.kw("TYPE");
                        self.space();
                        self.object_names(names);
                    }
                    GrantObjects::AllTablesInSchema(names) => {
                        self.kw("ALL");
                        self.space();
                        self.kw("TABLES");
                        self.space();
                        self.kw("IN");
                        self.space();
                        self.kw("SCHEMA");
                        self.space();
                        self.object_names(names);
                    }
                    GrantObjects::AllSequencesInSchema(names) => {
                        self.kw("ALL");
                        self.space();
                        self.kw("SEQUENCES");
                        self.space();
                        self.kw("IN");
                        self.space();
                        self.kw("SCHEMA");
                        self.space();
                        self.object_names(names);
                    }
                    GrantObjects::AllFunctionsInSchema(names) => {
                        self.kw("ALL");
                        self.space();
                        self.kw("FUNCTIONS");
                        self.space();
                        self.kw("IN");
                        self.space();
                        self.kw("SCHEMA");
                        self.space();
                        self.object_names(names);
                    }
                }
            }
        }
        self.space();
        self.kw(if grant.revoke { "FROM" } else { "TO" });
        self.space();
        self.role_specs(&grant.grantees);
        if !grant.revoke && grant.grant_option {
            self.space();
            self.kw("WITH");
            self.space();
            self.kw("GRANT");
            self.space();
            self.kw("OPTION");
        }
        if !grant.revoke && grant.admin_option {
            self.space();
            self.kw("WITH");
            self.space();
            self.kw("ADMIN");
            self.space();
            self.kw("OPTION");
        }
        if grant.revoke && grant.cascade {
            self.space();
            self.kw("CASCADE");
        }
    }

    fn role_specs(&mut self, roles: &[RoleSpec]) {
        for (index, role) in roles.iter().enumerate() {
            if index > 0 {
                self.push_char(',');
                self.space();
            }
            match role {
                RoleSpec::Public => self.kw("PUBLIC"),
                RoleSpec::CurrentUser => self.kw("CURRENT_USER"),
                RoleSpec::SessionUser => self.kw("SESSION_USER"),
                RoleSpec::Name(name) => self.ident(name),
            }
        }
    }

    fn object_names(&mut self, names: &[ObjectName]) {
        for (index, name) in names.iter().enumerate() {
            if index > 0 {
                self.push_char(',');
                self.space();
            }
            self.object_name(name);
        }
    }

    fn raw_role_value(&mut self, value: &str) {
        let all_digits = !value.is_empty() && value.chars().all(|c| c.is_ascii_digit());
        let bare_word = !value.is_empty()
            && !value.starts_with(|c: char| c.is_ascii_digit())
            && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if all_digits || bare_word {
            self.push(value);
        } else {
            self.string_literal(value);
        }
    }

    fn create_domain_stmt(&mut self, create: &CreateDomainStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("DOMAIN");
        self.space();
        self.object_name(&create.name);
        self.space();
        self.kw("AS");
        self.space();
        self.type_name(&create.type_name);
        if let Some(collate) = &create.collate {
            self.space();
            self.kw("COLLATE");
            self.space();
            self.object_name(collate);
        }
        if let Some(default) = &create.default {
            self.space();
            self.kw("DEFAULT");
            self.space();
            self.expr(default);
        }
        for constraint in &create.constraints {
            self.space();
            self.column_constraint(constraint);
        }
    }

    fn alter_domain_stmt(&mut self, alter: &AlterDomainStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("DOMAIN");
        self.space();
        self.object_name(&alter.name);
        self.space();
        match &alter.action {
            AlterDomainAction::SetDefault(expr) => {
                self.kw("SET");
                self.space();
                self.kw("DEFAULT");
                self.space();
                self.expr(expr);
            }
            AlterDomainAction::DropDefault => {
                self.kw("DROP");
                self.space();
                self.kw("DEFAULT");
            }
            AlterDomainAction::SetNotNull => {
                self.kw("SET");
                self.space();
                self.kw("NOT NULL");
            }
            AlterDomainAction::DropNotNull => {
                self.kw("DROP");
                self.space();
                self.kw("NOT NULL");
            }
            AlterDomainAction::AddConstraint {
                name,
                expression,
                not_valid,
            } => {
                self.kw("ADD");
                self.space();
                if let Some(name) = name {
                    self.kw("CONSTRAINT");
                    self.space();
                    self.ident(name);
                    self.space();
                }
                self.kw("CHECK");
                self.space();
                self.push_char('(');
                self.expr(expression);
                self.push_char(')');
                if *not_valid {
                    self.space();
                    self.kw("NOT VALID");
                }
            }
            AlterDomainAction::DropConstraint {
                if_exists,
                name,
                cascade,
            } => {
                self.kw("DROP");
                self.space();
                self.kw("CONSTRAINT");
                self.space();
                if *if_exists {
                    self.kw("IF EXISTS");
                    self.space();
                }
                self.ident(name);
                if *cascade {
                    self.space();
                    self.kw("CASCADE");
                }
            }
            AlterDomainAction::RenameConstraint { old, new } => {
                self.kw("RENAME");
                self.space();
                self.kw("CONSTRAINT");
                self.space();
                self.ident(old);
                self.space();
                self.kw("TO");
                self.space();
                self.ident(new);
            }
            AlterDomainAction::ValidateConstraint(name) => {
                self.kw("VALIDATE");
                self.space();
                self.kw("CONSTRAINT");
                self.space();
                self.ident(name);
            }
            AlterDomainAction::OwnerTo(name) => {
                self.kw("OWNER");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            AlterDomainAction::SetSchema(name) => {
                self.kw("SET");
                self.space();
                self.kw("SCHEMA");
                self.space();
                self.ident(name);
            }
        }
    }

    fn create_type_stmt(&mut self, create: &CreateTypeStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("TYPE");
        self.space();
        self.object_name(&create.name);
        if !create.labels.is_empty() {
            self.space();
            self.kw("AS");
            self.space();
            self.kw("ENUM");
            self.space();
            self.push_char('(');
            for (index, label) in create.labels.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.string_literal(label);
            }
            self.push_char(')');
        } else if !create.attributes.is_empty() {
            self.space();
            self.kw("AS");
            self.space();
            self.push_char('(');
            for (index, attribute) in create.attributes.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.column_def(attribute);
            }
            self.push_char(')');
        } else if !create.options.is_empty() {
            self.space();
            self.push_char('(');
            for (index, option) in create.options.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.ident(&option.name);
                self.space();
                self.push_char('=');
                self.space();
                self.loose_value(&option.value);
            }
            self.push_char(')');
        }
    }

    fn create_function_stmt(&mut self, create: &CreateFunctionStmt) {
        self.kw("CREATE");
        self.space();
        if create.or_replace {
            self.kw("OR");
            self.space();
            self.kw("REPLACE");
            self.space();
        }
        self.kw(if create.is_procedure {
            "PROCEDURE"
        } else {
            "FUNCTION"
        });
        self.space();
        self.word_object_name(&create.name);
        self.push_char('(');
        for (index, parameter) in create.args.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.function_parameter(parameter);
        }
        self.push_char(')');
        if !create.returns_table.is_empty() {
            self.space();
            self.kw("RETURNS");
            self.space();
            self.kw("TABLE");
            self.space();
            self.push_char('(');
            for (index, column) in create.returns_table.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.column_def(column);
            }
            self.push_char(')');
        } else if let Some(returns) = &create.returns {
            self.space();
            self.kw("RETURNS");
            self.space();
            if create.returns_set {
                self.kw("SETOF");
                self.space();
            }
            self.type_name(returns);
        }
        if let Some(language) = &create.language {
            self.space();
            self.kw("LANGUAGE");
            self.space();
            self.ident(language);
        }
        let begin_atomic = create
            .options
            .iter()
            .any(|option| option.name == "BEGIN ATOMIC");
        if let Some(body) = &create.body {
            self.space();
            if begin_atomic {
                self.push(body);
            } else {
                self.kw("AS");
                self.space();
                self.string_literal(body);
                if let Some(option) = create.options.iter().find(|option| option.name == "AS") {
                    if let Some(value) = &option.value {
                        self.push(", ");
                        self.string_literal(value);
                    }
                }
            }
        }
        for option in &create.options {
            if option.name == "AS" || option.name == "BEGIN ATOMIC" {
                continue;
            }
            self.space();
            self.push(&option.name);
            if let Some(value) = &option.value {
                self.space();
                if option.name == "SECURITY" || option.name == "SET" {
                    self.push(value);
                } else {
                    self.raw_role_value(value);
                }
            }
        }
    }

    fn function_parameter(&mut self, parameter: &FunctionParameter) {
        match parameter.mode {
            FunctionParamMode::In => {}
            FunctionParamMode::Out => {
                self.kw("OUT");
                self.space();
            }
            FunctionParamMode::InOut => {
                self.kw("INOUT");
                self.space();
            }
            FunctionParamMode::Variadic => {
                self.kw("VARIADIC");
                self.space();
            }
        }
        if let Some(name) = &parameter.name {
            self.ident(name);
            self.space();
        }
        self.type_name(&parameter.type_name);
        if let Some(default) = &parameter.default {
            self.space();
            self.kw("DEFAULT");
            self.space();
            self.expr(default);
        }
    }

    fn create_trigger_stmt(&mut self, create: &CreateTriggerStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("TRIGGER");
        self.space();
        self.ident(&create.name);
        self.space();
        match create.timing {
            TriggerTiming::Before => self.kw("BEFORE"),
            TriggerTiming::After => self.kw("AFTER"),
            TriggerTiming::InsteadOf => {
                self.kw("INSTEAD");
                self.space();
                self.kw("OF");
            }
        }
        self.space();
        for (index, event) in create.events.iter().enumerate() {
            if index > 0 {
                self.space();
                self.kw("OR");
                self.space();
            }
            match &event.kind {
                TriggerEventKind::Insert => self.kw("INSERT"),
                TriggerEventKind::Update(columns) => {
                    self.kw("UPDATE");
                    if !columns.is_empty() {
                        self.space();
                        self.kw("OF");
                        self.space();
                        self.ident_list(columns);
                    }
                }
                TriggerEventKind::Delete => self.kw("DELETE"),
                TriggerEventKind::Truncate => self.kw("TRUNCATE"),
            }
        }
        self.space();
        self.kw("ON");
        self.space();
        self.object_name(&create.table);
        if create.for_each_row {
            self.space();
            self.kw("FOR");
            self.space();
            self.kw("EACH");
            self.space();
            self.kw("ROW");
        }
        if let Some(when) = &create.when {
            self.space();
            self.kw("WHEN");
            self.space();
            self.push_char('(');
            self.expr(when);
            self.push_char(')');
        }
        self.space();
        self.kw("EXECUTE");
        self.space();
        self.kw("FUNCTION");
        self.space();
        self.object_name(&create.function);
        if !create.args.is_empty() {
            self.push_char('(');
            for (index, arg) in create.args.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.string_literal(arg);
            }
            self.push_char(')');
        }
    }

    fn raw_options(&mut self, options: &[RawOption]) {
        for (index, option) in options.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.push(&option.name);
            if let Some(value) = &option.value {
                self.push(" = ");
                self.push(value);
            }
        }
    }

    fn raw_option_list(&mut self, options: &[RawOption]) {
        self.push_char('(');
        self.raw_options(options);
        self.push_char(')');
    }

    fn create_publication_stmt(&mut self, create: &CreatePublicationStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("PUBLICATION");
        self.space();
        self.ident(&create.name);
        if let Some(target) = &create.target {
            self.space();
            self.kw("FOR");
            self.space();
            match target {
                PublicationTarget::AllTables => {
                    self.kw("ALL");
                    self.space();
                    self.kw("TABLES");
                }
                PublicationTarget::Tables(names) => {
                    self.kw("TABLE");
                    self.space();
                    for (index, name) in names.iter().enumerate() {
                        if index > 0 {
                            self.push(", ");
                        }
                        self.object_name(name);
                    }
                }
                PublicationTarget::TablesInSchema(names) => {
                    self.kw("TABLES");
                    self.space();
                    self.kw("IN");
                    self.space();
                    self.kw("SCHEMA");
                    self.space();
                    for (index, name) in names.iter().enumerate() {
                        if index > 0 {
                            self.push(", ");
                        }
                        self.object_name(name);
                    }
                }
            }
        }
        if !create.options.is_empty() {
            self.space();
            self.kw("WITH");
            self.space();
            self.raw_option_list(&create.options);
        }
    }

    fn alter_publication_stmt(&mut self, alter: &AlterPublicationStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("PUBLICATION");
        self.space();
        self.ident(&alter.name);
        self.space();
        match &alter.action {
            AlterPublicationAction::AddTables(names) => {
                self.kw("ADD");
                self.space();
                self.kw("TABLE");
                self.space();
                self.name_list(names);
            }
            AlterPublicationAction::SetTables(names) => {
                self.kw("SET");
                self.space();
                self.kw("TABLE");
                self.space();
                self.name_list(names);
            }
            AlterPublicationAction::DropTables(names) => {
                self.kw("DROP");
                self.space();
                self.kw("TABLE");
                self.space();
                self.name_list(names);
            }
            AlterPublicationAction::AddTablesInSchema(names) => {
                self.kw("ADD");
                self.space();
                self.kw("TABLES");
                self.space();
                self.kw("IN");
                self.space();
                self.kw("SCHEMA");
                self.space();
                self.name_list(names);
            }
            AlterPublicationAction::SetTablesInSchema(names) => {
                self.kw("SET");
                self.space();
                self.kw("TABLES");
                self.space();
                self.kw("IN");
                self.space();
                self.kw("SCHEMA");
                self.space();
                self.name_list(names);
            }
            AlterPublicationAction::DropTablesInSchema(names) => {
                self.kw("DROP");
                self.space();
                self.kw("TABLES");
                self.space();
                self.kw("IN");
                self.space();
                self.kw("SCHEMA");
                self.space();
                self.name_list(names);
            }
            AlterPublicationAction::SetOptions(options) => {
                self.kw("SET");
                self.space();
                self.raw_option_list(options);
            }
            AlterPublicationAction::RenameTo(name) => {
                self.kw("RENAME");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            AlterPublicationAction::OwnerTo(name) => {
                self.kw("OWNER");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
        }
    }

    fn name_list(&mut self, names: &[ObjectName]) {
        for (index, name) in names.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.object_name(name);
        }
    }

    fn create_subscription_stmt(&mut self, create: &CreateSubscriptionStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("SUBSCRIPTION");
        self.space();
        self.ident(&create.name);
        self.space();
        self.kw("CONNECTION");
        self.space();
        self.string_literal(&create.connection);
        self.space();
        self.kw("PUBLICATION");
        self.space();
        for (index, publication) in create.publications.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.ident(publication);
        }
        if !create.options.is_empty() {
            self.space();
            self.kw("WITH");
            self.space();
            self.raw_option_list(&create.options);
        }
    }

    fn alter_subscription_stmt(&mut self, alter: &AlterSubscriptionStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("SUBSCRIPTION");
        self.space();
        self.ident(&alter.name);
        self.space();
        match &alter.action {
            AlterSubscriptionAction::Connection(connection) => {
                self.kw("CONNECTION");
                self.space();
                self.string_literal(connection);
            }
            AlterSubscriptionAction::SetPublication(publications) => {
                self.kw("SET");
                self.space();
                self.kw("PUBLICATION");
                self.space();
                self.publication_names(publications);
            }
            AlterSubscriptionAction::AddPublication(publications) => {
                self.kw("ADD");
                self.space();
                self.kw("PUBLICATION");
                self.space();
                self.publication_names(publications);
            }
            AlterSubscriptionAction::DropPublication(publications) => {
                self.kw("DROP");
                self.space();
                self.kw("PUBLICATION");
                self.space();
                self.publication_names(publications);
            }
            AlterSubscriptionAction::RefreshPublication => {
                self.kw("REFRESH");
                self.space();
                self.kw("PUBLICATION");
            }
            AlterSubscriptionAction::Enable => self.kw("ENABLE"),
            AlterSubscriptionAction::Disable => self.kw("DISABLE"),
            AlterSubscriptionAction::SetOptions(options) => {
                self.kw("SET");
                self.space();
                self.raw_option_list(options);
            }
            AlterSubscriptionAction::RenameTo(name) => {
                self.kw("RENAME");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
        }
    }

    fn publication_names(&mut self, publications: &[Ident]) {
        for (index, publication) in publications.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.ident(publication);
        }
    }

    fn create_aggregate_stmt(&mut self, create: &CreateAggregateStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("AGGREGATE");
        self.space();
        self.object_name(&create.name);
        self.space();
        if create.legacy {
            self.raw_option_list(&create.options);
        } else {
            self.push_char('(');
            for (index, argument) in create.args.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.type_name(argument);
            }
            self.push_char(')');
            self.space();
            self.raw_option_list(&create.options);
        }
    }

    fn create_text_search_stmt(&mut self, create: &CreateTextSearchStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("TEXT");
        self.space();
        self.kw("SEARCH");
        self.space();
        self.text_search_kind(create.kind);
        self.space();
        self.object_name(&create.name);
        self.space();
        self.raw_option_list(&create.options);
    }

    fn text_search_kind(&mut self, kind: TextSearchKind) {
        match kind {
            TextSearchKind::Configuration => self.kw("CONFIGURATION"),
            TextSearchKind::Dictionary => self.kw("DICTIONARY"),
            TextSearchKind::Parser => self.kw("PARSER"),
            TextSearchKind::Template => self.kw("TEMPLATE"),
        }
    }

    fn alter_text_search_stmt(&mut self, alter: &AlterTextSearchStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("TEXT");
        self.space();
        self.kw("SEARCH");
        self.space();
        self.text_search_kind(alter.kind);
        self.space();
        if alter.if_exists {
            self.kw("IF");
            self.space();
            self.kw("EXISTS");
            self.space();
        }
        self.object_name(&alter.name);
        self.space();
        match &alter.action {
            TextSearchAction::Options(options) => self.raw_option_list(options),
            TextSearchAction::AddMapping {
                token_types,
                dictionaries,
            } => {
                self.kw("ADD");
                self.space();
                self.kw("MAPPING");
                self.space();
                self.kw("FOR");
                self.space();
                self.ident_list(token_types);
                self.space();
                self.kw("WITH");
                self.space();
                self.name_list(dictionaries);
            }
            TextSearchAction::AlterMapping {
                token_types,
                dictionaries,
            } => {
                self.kw("ALTER");
                self.space();
                self.kw("MAPPING");
                self.space();
                self.kw("FOR");
                self.space();
                self.ident_list(token_types);
                self.space();
                self.kw("WITH");
                self.space();
                self.name_list(dictionaries);
            }
            TextSearchAction::DropMapping {
                if_exists,
                token_types,
            } => {
                self.kw("DROP");
                self.space();
                self.kw("MAPPING");
                if *if_exists {
                    self.space();
                    self.kw("IF");
                    self.space();
                    self.kw("EXISTS");
                }
                self.space();
                self.kw("FOR");
                self.space();
                self.ident_list(token_types);
            }
            TextSearchAction::RenameTo(name) => {
                self.kw("RENAME");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            TextSearchAction::OwnerTo(name) => {
                self.kw("OWNER");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            TextSearchAction::SetSchema(name) => {
                self.kw("SET");
                self.space();
                self.kw("SCHEMA");
                self.space();
                self.ident(name);
            }
        }
    }

    fn create_statistics_stmt(&mut self, create: &CreateStatisticsStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("STATISTICS");
        if create.if_not_exists {
            self.space();
            self.kw("IF");
            self.space();
            self.kw("NOT");
            self.space();
            self.kw("EXISTS");
        }
        if let Some(name) = &create.name {
            self.space();
            self.object_name(name);
        }
        if !create.kinds.is_empty() {
            self.space();
            self.push_char('(');
            self.ident_list(&create.kinds);
            self.push_char(')');
        }
        self.space();
        self.kw("ON");
        self.space();
        self.expr_list(&create.columns);
        self.space();
        self.kw("FROM");
        self.space();
        self.object_name(&create.table);
    }

    fn alter_statistics_stmt(&mut self, alter: &AlterStatisticsStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("STATISTICS");
        self.space();
        self.object_name(&alter.name);
        self.space();
        match &alter.action {
            AlterStatisticsAction::SetStatistics(value) => {
                self.kw("SET");
                self.space();
                self.kw("STATISTICS");
                self.space();
                self.expr(value);
            }
            AlterStatisticsAction::RenameTo(name) => {
                self.kw("RENAME");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            AlterStatisticsAction::OwnerTo(name) => {
                self.kw("OWNER");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            AlterStatisticsAction::SetSchema(name) => {
                self.kw("SET");
                self.space();
                self.kw("SCHEMA");
                self.space();
                self.ident(name);
            }
        }
    }

    fn create_cast_stmt(&mut self, create: &CreateCastStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("CAST");
        self.space();
        self.push_char('(');
        self.type_name(&create.source);
        self.space();
        self.kw("AS");
        self.space();
        self.type_name(&create.target);
        self.push_char(')');
        self.space();
        match &create.method {
            CastMethod::Function { name, args } => {
                self.kw("WITH");
                self.space();
                self.kw("FUNCTION");
                self.space();
                self.object_name(name);
                if let Some(args) = args {
                    self.push_char('(');
                    for (index, argument) in args.iter().enumerate() {
                        if index > 0 {
                            self.push(", ");
                        }
                        self.type_name(argument);
                    }
                    self.push_char(')');
                }
            }
            CastMethod::WithoutFunction => {
                self.kw("WITHOUT");
                self.space();
                self.kw("FUNCTION");
            }
            CastMethod::WithInout => {
                self.kw("WITH");
                self.space();
                self.kw("INOUT");
            }
        }
        if let Some(context) = create.context {
            self.space();
            self.kw("AS");
            self.space();
            match context {
                CastContext::Assignment => self.kw("ASSIGNMENT"),
                CastContext::Implicit => self.kw("IMPLICIT"),
            }
        }
    }

    fn create_operator_stmt(&mut self, create: &CreateOperatorStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("OPERATOR");
        self.space();
        self.push(&create.name);
        self.space();
        self.raw_option_list(&create.options);
    }

    fn create_operator_family_stmt(&mut self, create: &CreateOperatorFamilyStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("OPERATOR");
        self.space();
        self.kw("FAMILY");
        self.space();
        self.object_name(&create.name);
        self.space();
        self.kw("USING");
        self.space();
        self.ident(&create.method);
    }

    fn create_operator_class_stmt(&mut self, create: &CreateOperatorClassStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("OPERATOR");
        self.space();
        self.kw("CLASS");
        self.space();
        self.object_name(&create.name);
        if create.default {
            self.space();
            self.kw("DEFAULT");
        }
        self.space();
        self.kw("FOR");
        self.space();
        self.kw("TYPE");
        self.space();
        self.type_name(&create.type_name);
        self.space();
        self.kw("USING");
        self.space();
        self.ident(&create.method);
        if let Some(family) = &create.family {
            self.space();
            self.kw("FAMILY");
            self.space();
            self.object_name(family);
        }
        self.space();
        self.kw("AS");
        self.space();
        for (index, item) in create.items.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            match item {
                OperatorClassItem::Storage(type_name) => {
                    self.kw("STORAGE");
                    self.space();
                    self.type_name(type_name);
                }
                OperatorClassItem::Operator {
                    number,
                    name,
                    left,
                    right,
                    purpose,
                } => {
                    self.kw("OPERATOR");
                    self.space();
                    self.expr(number);
                    self.space();
                    self.push(name);
                    if left.is_some() || right.is_some() {
                        self.push_char('(');
                        if let Some(left) = left {
                            self.type_name(left);
                        }
                        self.push(", ");
                        if let Some(right) = right {
                            self.type_name(right);
                        }
                        self.push_char(')');
                    }
                    if let Some(purpose) = purpose {
                        self.space();
                        self.kw("FOR");
                        self.space();
                        match purpose {
                            OperatorPurpose::Search => self.kw("SEARCH"),
                            OperatorPurpose::OrderBy(family) => {
                                self.kw("ORDER");
                                self.space();
                                self.kw("BY");
                                self.space();
                                self.object_name(family);
                            }
                        }
                    }
                }
                OperatorClassItem::Function { number, args, name } => {
                    self.kw("FUNCTION");
                    self.space();
                    self.expr(number);
                    if !args.is_empty() {
                        self.push_char('(');
                        for (index, argument) in args.iter().enumerate() {
                            if index > 0 {
                                self.push(", ");
                            }
                            self.type_name(argument);
                        }
                        self.push_char(')');
                    }
                    self.space();
                    self.object_name(name);
                }
            }
        }
    }

    fn create_policy_stmt(&mut self, create: &CreatePolicyStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("POLICY");
        self.space();
        self.ident(&create.name);
        self.space();
        self.kw("ON");
        self.space();
        self.object_name(&create.table);
        if let Some(permissive) = create.permissive {
            self.space();
            self.kw("AS");
            self.space();
            if permissive {
                self.kw("PERMISSIVE");
            } else {
                self.kw("RESTRICTIVE");
            }
        }
        if let Some(command) = create.command {
            self.space();
            self.kw("FOR");
            self.space();
            self.policy_command(command);
        }
        if !create.roles.is_empty() {
            self.space();
            self.kw("TO");
            self.space();
            self.ident_list(&create.roles);
        }
        if let Some(using) = &create.using {
            self.space();
            self.kw("USING");
            self.space();
            self.push_char('(');
            self.expr(using);
            self.push_char(')');
        }
        if let Some(with_check) = &create.with_check {
            self.space();
            self.kw("WITH");
            self.space();
            self.kw("CHECK");
            self.space();
            self.push_char('(');
            self.expr(with_check);
            self.push_char(')');
        }
    }

    fn policy_command(&mut self, command: PolicyCommand) {
        match command {
            PolicyCommand::All => self.kw("ALL"),
            PolicyCommand::Select => self.kw("SELECT"),
            PolicyCommand::Insert => self.kw("INSERT"),
            PolicyCommand::Update => self.kw("UPDATE"),
            PolicyCommand::Delete => self.kw("DELETE"),
        }
    }

    fn alter_policy_stmt(&mut self, alter: &AlterPolicyStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("POLICY");
        self.space();
        self.ident(&alter.name);
        self.space();
        self.kw("ON");
        self.space();
        self.object_name(&alter.table);
        if let Some(new_name) = &alter.new_name {
            self.space();
            self.kw("RENAME");
            self.space();
            self.kw("TO");
            self.space();
            self.ident(new_name);
        }
        if let Some(roles) = &alter.roles {
            self.space();
            self.kw("TO");
            self.space();
            self.ident_list(roles);
        }
        if let Some(using) = &alter.using {
            self.space();
            self.kw("USING");
            self.space();
            self.push_char('(');
            self.expr(using);
            self.push_char(')');
        }
        if let Some(with_check) = &alter.with_check {
            self.space();
            self.kw("WITH");
            self.space();
            self.kw("CHECK");
            self.space();
            self.push_char('(');
            self.expr(with_check);
            self.push_char(')');
        }
    }

    fn security_label_stmt(&mut self, label: &SecurityLabelStmt) {
        self.kw("SECURITY");
        self.space();
        self.kw("LABEL");
        if let Some(provider) = &label.provider {
            self.space();
            self.kw("FOR");
            self.space();
            self.ident(provider);
        }
        self.space();
        self.kw("ON");
        self.space();
        self.push(&label.object_type);
        self.space();
        self.dotted_word_name(&label.object);
        self.space();
        self.kw("IS");
        self.space();
        match &label.label {
            Some(text) => self.string_literal(text),
            None => self.kw("NULL"),
        }
    }

    fn import_foreign_schema_stmt(&mut self, import: &ImportForeignSchemaStmt) {
        self.kw("IMPORT");
        self.space();
        self.kw("FOREIGN");
        self.space();
        self.kw("SCHEMA");
        self.space();
        self.bare_word(&import.remote_schema);
        match &import.list {
            ImportList::All => {}
            ImportList::LimitTo(names) => {
                self.space();
                self.kw("LIMIT");
                self.space();
                self.kw("TO");
                self.space();
                self.push_char('(');
                self.ident_list(names);
                self.push_char(')');
            }
            ImportList::Except(names) => {
                self.space();
                self.kw("EXCEPT");
                self.space();
                self.push_char('(');
                self.ident_list(names);
                self.push_char(')');
            }
        }
        self.space();
        self.kw("FROM");
        self.space();
        self.kw("SERVER");
        self.space();
        self.bare_word(&import.server);
        self.space();
        self.kw("INTO");
        self.space();
        self.bare_word(&import.local_schema);
        if !import.options.is_empty() {
            self.space();
            self.kw("OPTIONS");
            self.space();
            self.raw_option_list(&import.options);
        }
    }

    fn create_foreign_table_stmt(&mut self, create: &CreateForeignTableStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("FOREIGN");
        self.space();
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
        self.space();
        self.kw("SERVER");
        self.space();
        self.ident(&create.server);
        if !create.options.is_empty() {
            self.space();
            self.kw("OPTIONS");
            self.space();
            self.raw_option_list(&create.options);
        }
    }

    fn alter_type_stmt(&mut self, alter: &AlterTypeStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("TYPE");
        self.space();
        self.object_name(&alter.name);
        self.space();
        match &alter.action {
            AlterTypeAction::AddValue {
                if_not_exists,
                value,
                position,
            } => {
                self.kw("ADD");
                self.space();
                self.kw("VALUE");
                if *if_not_exists {
                    self.space();
                    self.kw("IF");
                    self.space();
                    self.kw("NOT");
                    self.space();
                    self.kw("EXISTS");
                }
                self.space();
                self.string_literal(value);
                if let Some((before, neighbour)) = position {
                    self.space();
                    if *before {
                        self.kw("BEFORE");
                    } else {
                        self.kw("AFTER");
                    }
                    self.space();
                    self.string_literal(neighbour);
                }
            }
            AlterTypeAction::AlterAttribute { name, type_name } => {
                self.kw("ALTER");
                self.space();
                self.kw("ATTRIBUTE");
                self.space();
                self.ident(name);
                self.space();
                self.kw("TYPE");
                self.space();
                self.type_name(type_name);
            }
            AlterTypeAction::AddAttribute { name, type_name } => {
                self.kw("ADD");
                self.space();
                self.kw("ATTRIBUTE");
                self.space();
                self.ident(name);
                self.space();
                self.type_name(type_name);
            }
            AlterTypeAction::DropAttribute { if_exists, name } => {
                self.kw("DROP");
                self.space();
                self.kw("ATTRIBUTE");
                self.space();
                if *if_exists {
                    self.kw("IF");
                    self.space();
                    self.kw("EXISTS");
                    self.space();
                }
                self.ident(name);
            }
            AlterTypeAction::RenameValue { old, new } => {
                self.kw("RENAME");
                self.space();
                self.kw("VALUE");
                self.space();
                self.string_literal(old);
                self.space();
                self.kw("TO");
                self.space();
                self.string_literal(new);
            }
            AlterTypeAction::RenameTo(name) => {
                self.kw("RENAME");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            AlterTypeAction::RenameAttribute { old, new } => {
                self.kw("RENAME");
                self.space();
                self.kw("ATTRIBUTE");
                self.space();
                self.ident(old);
                self.space();
                self.kw("TO");
                self.space();
                self.ident(new);
            }
            AlterTypeAction::SetSchema(name) => {
                self.kw("SET");
                self.space();
                self.kw("SCHEMA");
                self.space();
                self.ident(name);
            }
            AlterTypeAction::OwnerTo(name) => {
                self.kw("OWNER");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
        }
    }

    fn alter_role_stmt(&mut self, alter: &AlterRoleStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("ROLE");
        self.space();
        self.ident(&alter.name);
        self.space();
        match &alter.action {
            AlterRoleAction::Options(options) => {
                for (index, option) in options.iter().enumerate() {
                    if index > 0 {
                        self.space();
                    }
                    self.push(&option.name);
                    if let Some(value) = &option.value {
                        self.space();
                        self.raw_role_value(value);
                    }
                }
            }
            AlterRoleAction::RenameTo(name) => {
                self.kw("RENAME");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            AlterRoleAction::Set { name, value } => {
                self.kw("SET");
                self.space();
                self.spaced_word_name(name);
                self.space();
                self.kw("TO");
                self.space();
                self.set_value(value);
            }
            AlterRoleAction::Reset(name) => {
                self.kw("RESET");
                self.space();
                self.spaced_word_name(name);
            }
        }
    }

    fn alter_database_stmt(&mut self, alter: &AlterDatabaseStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("DATABASE");
        self.space();
        self.ident(&alter.name);
        self.space();
        match &alter.action {
            AlterDatabaseAction::Options(options) => {
                self.kw("WITH");
                self.space();
                for (index, option) in options.iter().enumerate() {
                    if index > 0 {
                        self.space();
                    }
                    self.push(&option.name);
                    if let Some(value) = &option.value {
                        self.space();
                        self.raw_role_value(value);
                    }
                }
            }
            AlterDatabaseAction::RenameTo(name) => {
                self.kw("RENAME");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            AlterDatabaseAction::OwnerTo(name) => {
                self.kw("OWNER");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            AlterDatabaseAction::Set { name, value } => {
                self.kw("SET");
                self.space();
                self.spaced_word_name(name);
                self.space();
                self.kw("TO");
                self.space();
                self.set_value(value);
            }
            AlterDatabaseAction::Reset(name) => {
                self.kw("RESET");
                self.space();
                self.spaced_word_name(name);
            }
            AlterDatabaseAction::RefreshCollation => {
                self.kw("REFRESH");
                self.space();
                self.kw("COLLATION");
                self.space();
                self.kw("VERSION");
            }
            AlterDatabaseAction::SetTablespace(tablespace) => {
                self.kw("SET");
                self.space();
                self.kw("TABLESPACE");
                self.space();
                self.object_name(tablespace);
            }
        }
    }

    fn alter_tablespace_stmt(&mut self, alter: &AlterTablespaceStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("TABLESPACE");
        self.space();
        self.ident(&alter.name);
        self.space();
        match &alter.action {
            AlterTablespaceAction::RenameTo(name) => {
                self.kw("RENAME");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            AlterTablespaceAction::OwnerTo(name) => {
                self.kw("OWNER");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            AlterTablespaceAction::SetOptions(options) => {
                self.kw("SET");
                self.space();
                self.push_char('(');
                for (index, option) in options.iter().enumerate() {
                    if index > 0 {
                        self.push(", ");
                    }
                    self.ident(&option.name);
                    self.space();
                    self.push_char('=');
                    self.space();
                    self.loose_value(&option.value);
                }
                self.push_char(')');
            }
            AlterTablespaceAction::ResetOptions(options) => {
                self.kw("RESET");
                self.space();
                self.push_char('(');
                for (index, option) in options.iter().enumerate() {
                    if index > 0 {
                        self.push(", ");
                    }
                    self.ident(option);
                }
                self.push_char(')');
            }
        }
    }

    fn alter_schema_stmt(&mut self, alter: &AlterSchemaStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("SCHEMA");
        self.space();
        self.ident(&alter.name);
        self.space();
        match &alter.action {
            AlterSchemaAction::RenameTo(name) => {
                self.kw("RENAME");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            AlterSchemaAction::OwnerTo(name) => {
                self.kw("OWNER");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
        }
    }

    fn create_table_as_stmt(&mut self, create: &CreateTableAsStmt) {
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
        if !create.columns.is_empty() {
            self.space();
            self.push_char('(');
            self.ident_list(&create.columns);
            self.push_char(')');
        }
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
        if let Some(on_commit) = &create.on_commit {
            self.space();
            self.kw("ON");
            self.space();
            self.kw("COMMIT");
            self.space();
            self.push(on_commit);
        }
        self.space();
        self.kw("AS");
        self.space();
        if let Some(execute) = &create.execute {
            self.kw("EXECUTE");
            self.space();
            self.ident(&execute.name);
            if !execute.params.is_empty() {
                self.space();
                self.push_char('(');
                self.expr_list(&execute.params);
                self.push_char(')');
            }
        } else {
            self.select_stmt(&create.query);
        }
        if let Some(with_data) = create.with_data {
            self.space();
            self.kw("WITH");
            self.space();
            if !with_data {
                self.kw("NO");
                self.space();
            }
            self.kw("DATA");
        }
    }

    fn refresh_materialized_view_stmt(&mut self, stmt: &RefreshMaterializedViewStmt) {
        self.kw("REFRESH");
        self.space();
        self.kw("MATERIALIZED");
        self.space();
        self.kw("VIEW");
        if stmt.concurrently {
            self.space();
            self.kw("CONCURRENTLY");
        }
        self.space();
        self.object_name(&stmt.name);
        match stmt.with_data {
            Some(true) => {
                self.space();
                self.kw("WITH");
                self.space();
                self.kw("DATA");
            }
            Some(false) => {
                self.space();
                self.kw("WITH");
                self.space();
                self.kw("NO");
                self.space();
                self.kw("DATA");
            }
            None => {}
        }
    }

    fn create_materialized_view_stmt(&mut self, create: &CreateMaterializedViewStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("MATERIALIZED");
        self.space();
        self.kw("VIEW");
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
        if !create.columns.is_empty() {
            self.space();
            self.push_char('(');
            self.ident_list(&create.columns);
            self.push_char(')');
        }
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
        self.space();
        self.kw("AS");
        self.space();
        self.select_stmt(&create.query);
        if let Some(with_data) = create.with_data {
            self.space();
            self.kw("WITH");
            self.space();
            if !with_data {
                self.kw("NO");
                self.space();
            }
            self.kw("DATA");
        }
    }

    fn create_extension_stmt(&mut self, create: &CreateExtensionStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("EXTENSION");
        self.space();
        if create.if_not_exists {
            self.kw("IF");
            self.space();
            self.kw("NOT");
            self.space();
            self.kw("EXISTS");
            self.space();
        }
        self.ident(&create.name);
        let mut with = false;
        if let Some(schema) = &create.schema {
            self.space();
            self.kw("WITH");
            self.space();
            with = true;
            self.kw("SCHEMA");
            self.space();
            self.ident(schema);
        }
        if let Some(version) = &create.version {
            self.space();
            if !with {
                self.kw("WITH");
                self.space();
                with = true;
            }
            self.kw("VERSION");
            self.space();
            self.raw_option_value(version);
        }
        if create.cascade {
            self.space();
            if !with {
                self.kw("WITH");
                self.space();
            }
            self.kw("CASCADE");
        }
    }

    fn alter_extension_stmt(&mut self, alter: &AlterExtensionStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("EXTENSION");
        self.space();
        self.ident(&alter.name);
        self.space();
        match &alter.action {
            AlterExtensionAction::Update(version) => {
                self.kw("UPDATE");
                if let Some(version) = version {
                    self.space();
                    self.kw("TO");
                    self.space();
                    self.raw_option_value(version);
                }
            }
            AlterExtensionAction::SetSchema(schema) => {
                self.kw("SET");
                self.space();
                self.kw("SCHEMA");
                self.space();
                self.ident(schema);
            }
        }
    }

    fn alter_options(&mut self, options: &[AlterOption]) {
        self.kw("OPTIONS");
        self.space();
        self.push_char('(');
        for (index, option) in options.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            if let Some(action) = option.action {
                match action {
                    AlterOptionAction::Add => self.kw("ADD"),
                    AlterOptionAction::Set => self.kw("SET"),
                    AlterOptionAction::Drop => self.kw("DROP"),
                }
                self.space();
            }
            self.push(&option.name);
            if let Some(value) = &option.value {
                self.space();
                self.raw_role_value(value);
            }
        }
        self.push_char(')');
    }

    fn create_server_stmt(&mut self, create: &CreateServerStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("SERVER");
        self.space();
        if create.if_not_exists {
            self.kw("IF");
            self.space();
            self.kw("NOT");
            self.space();
            self.kw("EXISTS");
            self.space();
        }
        self.ident(&create.name);
        if let Some(server_type) = &create.server_type {
            self.space();
            self.kw("TYPE");
            self.space();
            self.raw_role_value(server_type);
        }
        if let Some(version) = &create.version {
            self.space();
            self.kw("VERSION");
            self.space();
            self.raw_role_value(version);
        }
        if let Some(wrapper) = &create.foreign_data_wrapper {
            self.space();
            self.kw("FOREIGN");
            self.space();
            self.kw("DATA");
            self.space();
            self.kw("WRAPPER");
            self.space();
            self.object_name(wrapper);
        }
        if !create.options.is_empty() {
            self.space();
            self.kw("OPTIONS");
            self.space();
            self.raw_option_list(&create.options);
        }
    }

    fn alter_server_stmt(&mut self, alter: &AlterServerStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("SERVER");
        self.space();
        self.ident(&alter.name);
        if let Some(version) = &alter.version {
            self.space();
            self.kw("VERSION");
            self.space();
            self.raw_role_value(version);
        }
        if !alter.options.is_empty() {
            self.space();
            self.alter_options(&alter.options);
        }
    }

    fn create_user_mapping_stmt(&mut self, create: &CreateUserMappingStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("USER");
        self.space();
        self.kw("MAPPING");
        self.space();
        if create.if_not_exists {
            self.kw("IF");
            self.space();
            self.kw("NOT");
            self.space();
            self.kw("EXISTS");
            self.space();
        }
        self.kw("FOR");
        self.space();
        self.bare_word(&create.user);
        self.space();
        self.kw("SERVER");
        self.space();
        self.bare_word(&create.server);
        if !create.options.is_empty() {
            self.space();
            self.kw("OPTIONS");
            self.space();
            self.raw_option_list(&create.options);
        }
    }

    fn alter_user_mapping_stmt(&mut self, alter: &AlterUserMappingStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("USER");
        self.space();
        self.kw("MAPPING");
        self.space();
        self.kw("FOR");
        self.space();
        self.bare_word(&alter.user);
        self.space();
        self.kw("SERVER");
        self.space();
        self.bare_word(&alter.server);
        self.space();
        self.alter_options(&alter.options);
    }

    fn create_access_method_stmt(&mut self, create: &CreateAccessMethodStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("ACCESS");
        self.space();
        self.kw("METHOD");
        self.space();
        self.ident(&create.name);
        self.space();
        self.kw("TYPE");
        self.space();
        match create.method_type {
            AccessMethodType::Index => self.kw("INDEX"),
            AccessMethodType::Table => self.kw("TABLE"),
        }
        self.space();
        self.kw("HANDLER");
        self.space();
        self.object_name(&create.handler);
    }

    fn create_collation_stmt(&mut self, create: &CreateCollationStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("COLLATION");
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
        if let Some(from) = &create.from {
            self.space();
            self.kw("FROM");
            self.space();
            self.object_name(from);
        }
        if !create.options.is_empty() {
            self.space();
            self.raw_option_list(&create.options);
        }
    }

    fn alter_collation_stmt(&mut self, alter: &AlterCollationStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("COLLATION");
        self.space();
        self.object_name(&alter.name);
        self.space();
        match &alter.action {
            AlterCollationAction::RenameTo(name) => {
                self.kw("RENAME");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            AlterCollationAction::OwnerTo(name) => {
                self.kw("OWNER");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            AlterCollationAction::SetSchema(name) => {
                self.kw("SET");
                self.space();
                self.kw("SCHEMA");
                self.space();
                self.ident(name);
            }
        }
    }

    fn create_conversion_stmt(&mut self, create: &CreateConversionStmt) {
        self.kw("CREATE");
        self.space();
        if create.default {
            self.kw("DEFAULT");
            self.space();
        }
        self.kw("CONVERSION");
        self.space();
        self.object_name(&create.name);
        self.space();
        self.kw("FOR");
        self.space();
        self.string_literal(&create.for_encoding);
        self.space();
        self.kw("TO");
        self.space();
        self.string_literal(&create.to_encoding);
        self.space();
        self.kw("FROM");
        self.space();
        self.object_name(&create.function);
    }

    fn create_language_stmt(&mut self, create: &CreateLanguageStmt) {
        self.kw("CREATE");
        self.space();
        if create.or_replace {
            self.kw("OR");
            self.space();
            self.kw("REPLACE");
            self.space();
        }
        if create.trusted {
            self.kw("TRUSTED");
            self.space();
        }
        self.kw("LANGUAGE");
        self.space();
        self.ident(&create.name);
        if let Some(handler) = &create.handler {
            self.space();
            self.kw("HANDLER");
            self.space();
            self.object_name(handler);
        }
        if let Some(inline) = &create.inline {
            self.space();
            self.kw("INLINE");
            self.space();
            self.object_name(inline);
        }
        if let Some(validator) = &create.validator {
            self.space();
            self.kw("VALIDATOR");
            self.space();
            self.object_name(validator);
        }
    }

    fn transform_function(&mut self, function: &TransformFunction) {
        self.object_name(&function.function);
        if !function.args.is_empty() {
            self.push_char('(');
            for (index, argument) in function.args.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.type_name(argument);
            }
            self.push_char(')');
        }
    }

    fn create_transform_stmt(&mut self, create: &CreateTransformStmt) {
        self.kw("CREATE");
        self.space();
        if create.or_replace {
            self.kw("OR");
            self.space();
            self.kw("REPLACE");
            self.space();
        }
        self.kw("TRANSFORM");
        self.space();
        self.kw("FOR");
        self.space();
        self.type_name(&create.type_name);
        self.space();
        self.kw("LANGUAGE");
        self.space();
        self.ident(&create.language);
        self.space();
        self.push_char('(');
        let mut first = true;
        if let Some(from_sql) = &create.from_sql {
            self.kw("FROM");
            self.space();
            self.kw("SQL");
            self.space();
            self.kw("WITH");
            self.space();
            self.kw("FUNCTION");
            self.space();
            self.transform_function(from_sql);
            first = false;
        }
        if let Some(to_sql) = &create.to_sql {
            if !first {
                self.push(", ");
            }
            self.kw("TO");
            self.space();
            self.kw("SQL");
            self.space();
            self.kw("WITH");
            self.space();
            self.kw("FUNCTION");
            self.space();
            self.transform_function(to_sql);
        }
        self.push_char(')');
    }

    fn create_event_trigger_stmt(&mut self, create: &CreateEventTriggerStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("EVENT");
        self.space();
        self.kw("TRIGGER");
        self.space();
        self.ident(&create.name);
        self.space();
        self.kw("ON");
        self.space();
        self.ident(&create.event);
        if !create.when_tags.is_empty() {
            self.space();
            self.kw("WHEN");
            self.space();
            self.kw("TAG");
            self.space();
            self.kw("IN");
            self.space();
            self.push_char('(');
            for (index, tag) in create.when_tags.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.string_literal(tag);
            }
            self.push_char(')');
        }
        self.space();
        self.kw("EXECUTE");
        self.space();
        self.kw("FUNCTION");
        self.space();
        self.object_name(&create.function);
        self.push("()");
    }

    fn alter_event_trigger_stmt(&mut self, alter: &AlterEventTriggerStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("EVENT");
        self.space();
        self.kw("TRIGGER");
        self.space();
        self.ident(&alter.name);
        self.space();
        match &alter.action {
            AlterEventTriggerAction::Enable => self.kw("ENABLE"),
            AlterEventTriggerAction::Disable => self.kw("DISABLE"),
            AlterEventTriggerAction::EnableReplica => {
                self.kw("ENABLE");
                self.space();
                self.kw("REPLICA");
            }
            AlterEventTriggerAction::EnableAlways => {
                self.kw("ENABLE");
                self.space();
                self.kw("ALWAYS");
            }
            AlterEventTriggerAction::RenameTo(name) => {
                self.kw("RENAME");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
            AlterEventTriggerAction::OwnerTo(name) => {
                self.kw("OWNER");
                self.space();
                self.kw("TO");
                self.space();
                self.ident(name);
            }
        }
    }

    fn alter_system_stmt(&mut self, alter: &AlterSystemStmt) {
        self.kw("ALTER");
        self.space();
        self.kw("SYSTEM");
        self.space();
        match &alter.action {
            AlterSystemAction::Set { name, value } => {
                self.kw("SET");
                self.space();
                self.spaced_word_name(name);
                self.space();
                self.kw("TO");
                self.space();
                self.set_value(value);
            }
            AlterSystemAction::Reset(name) => {
                self.kw("RESET");
                self.space();
                self.spaced_word_name(name);
            }
            AlterSystemAction::ResetAll => {
                self.kw("RESET");
                self.space();
                self.kw("ALL");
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
        if let Some(partition) = &create.partition_of {
            self.space();
            self.kw("PARTITION");
            self.space();
            self.kw("OF");
            self.space();
            self.object_name(&partition.parent);
            self.space();
            if partition.bound == PartitionBound::Default {
                self.kw("DEFAULT");
            } else {
                self.kw("FOR");
                self.space();
                self.kw("VALUES");
                self.space();
                self.partition_bound(&partition.bound);
            }
        } else if let Some(of_type) = &create.of_type {
            self.space();
            self.kw("OF");
            self.space();
            self.type_name(of_type);
        } else {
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
            for like in &create.like {
                if !first {
                    self.push(", ");
                }
                first = false;
                self.kw("LIKE");
                self.space();
                self.object_name(&like.source);
                for option in &like.options {
                    self.space();
                    self.push(option);
                }
            }
            self.push_char(')');
        }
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
        if !create.inherits.is_empty() {
            self.space();
            self.kw("INHERITS");
            self.space();
            self.push_char('(');
            for (index, parent) in create.inherits.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.object_name(parent);
            }
            self.push_char(')');
        }
        if let Some(on_commit) = &create.on_commit {
            self.space();
            self.kw("ON");
            self.space();
            self.kw("COMMIT");
            self.space();
            self.push(on_commit);
        }
    }

    fn partition_bound(&mut self, bound: &PartitionBound) {
        match bound {
            PartitionBound::In(values) => {
                self.kw("IN");
                self.space();
                self.push_char('(');
                self.expr_list(values);
                self.push_char(')');
            }
            PartitionBound::FromTo { from, to } => {
                self.kw("FROM");
                self.space();
                self.push_char('(');
                self.expr_list(from);
                self.push_char(')');
                self.space();
                self.kw("TO");
                self.space();
                self.push_char('(');
                self.expr_list(to);
                self.push_char(')');
            }
            PartitionBound::With { modulus, remainder } => {
                self.kw("WITH");
                self.space();
                self.push_char('(');
                self.kw("MODULUS");
                self.space();
                self.expr(modulus);
                self.push(", ");
                self.kw("REMAINDER");
                self.space();
                self.expr(remainder);
                self.push_char(')');
            }
            PartitionBound::Default => self.kw("DEFAULT"),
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
        if create.only {
            self.kw("ONLY");
            self.space();
        }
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
            if let Some(opclass) = &column.opclass {
                self.space();
                self.object_name(opclass);
                if !column.opclass_options.is_empty() {
                    self.push_char('(');
                    for (option_index, option) in column.opclass_options.iter().enumerate() {
                        if option_index > 0 {
                            self.push(", ");
                        }
                        self.ident(&option.name);
                        self.space();
                        self.push_char('=');
                        self.space();
                        self.loose_value(&option.value);
                    }
                    self.push_char(')');
                }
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
        if !create.include.is_empty() {
            self.space();
            self.kw("INCLUDE");
            self.space();
            self.push_char('(');
            self.ident_list(&create.include);
            self.push_char(')');
        }
        if create.nulls_not_distinct {
            self.space();
            self.kw("NULLS");
            self.space();
            self.kw("NOT");
            self.space();
            self.kw("DISTINCT");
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
            DropObjectType::ForeignTable => {
                self.kw("FOREIGN");
                self.space();
                self.kw("TABLE");
            }
            DropObjectType::Index => self.kw("INDEX"),
            DropObjectType::View => self.kw("VIEW"),
            DropObjectType::MaterializedView => {
                self.kw("MATERIALIZED");
                self.space();
                self.kw("VIEW");
            }
            DropObjectType::Sequence => self.kw("SEQUENCE"),
            DropObjectType::Schema => self.kw("SCHEMA"),
            DropObjectType::Database => self.kw("DATABASE"),
            DropObjectType::Type => self.kw("TYPE"),
            DropObjectType::Function => self.kw("FUNCTION"),
            DropObjectType::Publication => self.kw("PUBLICATION"),
            DropObjectType::Subscription => self.kw("SUBSCRIPTION"),
            DropObjectType::Aggregate => self.kw("AGGREGATE"),
            DropObjectType::Statistics => self.kw("STATISTICS"),
            DropObjectType::Policy => self.kw("POLICY"),
            DropObjectType::Role => self.kw("ROLE"),
            DropObjectType::Domain => self.kw("DOMAIN"),
            DropObjectType::Cast => self.kw("CAST"),
            DropObjectType::Operator => self.kw("OPERATOR"),
            DropObjectType::OperatorClass => {
                self.kw("OPERATOR");
                self.space();
                self.kw("CLASS");
            }
            DropObjectType::OperatorFamily => {
                self.kw("OPERATOR");
                self.space();
                self.kw("FAMILY");
            }
            DropObjectType::Extension => self.kw("EXTENSION"),
            DropObjectType::Server => self.kw("SERVER"),
            DropObjectType::UserMapping => {
                self.kw("USER");
                self.space();
                self.kw("MAPPING");
            }
            DropObjectType::AccessMethod => {
                self.kw("ACCESS");
                self.space();
                self.kw("METHOD");
            }
            DropObjectType::Tablespace => self.kw("TABLESPACE"),
            DropObjectType::Trigger => self.kw("TRIGGER"),
            DropObjectType::Collation => self.kw("COLLATION"),
            DropObjectType::Conversion => self.kw("CONVERSION"),
            DropObjectType::Language => self.kw("LANGUAGE"),
            DropObjectType::Transform => self.kw("TRANSFORM"),
            DropObjectType::EventTrigger => {
                self.kw("EVENT");
                self.space();
                self.kw("TRIGGER");
            }
            DropObjectType::Rule => self.kw("RULE"),
            DropObjectType::TextSearchParser => {
                self.kw("TEXT");
                self.space();
                self.kw("SEARCH");
                self.space();
                self.kw("PARSER");
            }
            DropObjectType::TextSearchDictionary => {
                self.kw("TEXT");
                self.space();
                self.kw("SEARCH");
                self.space();
                self.kw("DICTIONARY");
            }
            DropObjectType::TextSearchTemplate => {
                self.kw("TEXT");
                self.space();
                self.kw("SEARCH");
                self.space();
                self.kw("TEMPLATE");
            }
            DropObjectType::TextSearchConfiguration => {
                self.kw("TEXT");
                self.space();
                self.kw("SEARCH");
                self.space();
                self.kw("CONFIGURATION");
            }
            DropObjectType::ForeignDataWrapper => {
                self.kw("FOREIGN");
                self.space();
                self.kw("DATA");
                self.space();
                self.kw("WRAPPER");
            }
            DropObjectType::Procedure => self.kw("PROCEDURE"),
        }
        self.space();
        if drop.concurrently {
            self.kw("CONCURRENTLY");
            self.space();
        }
        if drop.if_exists {
            self.kw("IF");
            self.space();
            self.kw("EXISTS");
            self.space();
        }
        if drop.object_type == DropObjectType::UserMapping {
            self.kw("FOR");
            self.space();
            if let Some(user) = &drop.user {
                self.bare_word(user);
            }
            self.space();
            self.kw("SERVER");
            self.space();
            if let Some(server) = &drop.server {
                self.bare_word(server);
            }
        } else if drop.object_type == DropObjectType::Transform {
            self.kw("FOR");
            self.space();
            if let Some(type_name) = &drop.transform_type {
                self.type_name(type_name);
            }
            self.space();
            self.kw("LANGUAGE");
            self.space();
            if let Some(language) = &drop.transform_language {
                self.ident(language);
            }
        } else {
            for (index, name) in drop.names.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.object_name(name);
                if drop.object_type == DropObjectType::Function
                    && let Some(signature) = drop.signatures.get(index)
                    && !signature.is_empty()
                {
                    self.push("(");
                    for (position, type_name) in signature.iter().enumerate() {
                        if position > 0 {
                            self.push(", ");
                        }
                        self.type_name(type_name);
                    }
                    self.push(")");
                }
            }
            if drop.object_type == DropObjectType::Trigger
                && let Some(table) = &drop.on_object
            {
                self.space();
                self.kw("ON");
                self.space();
                self.object_name(table);
            } else if let Some(relation) = &drop.relation {
                self.space();
                self.kw("ON");
                self.space();
                self.object_name(relation);
            }
        }
        if drop.cascade {
            self.space();
            self.kw("CASCADE");
        }
    }

    fn alter_table_stmt(&mut self, alter: &AlterTableStmt) {
        self.kw("ALTER");
        self.space();
        self.push(&alter.object_kind);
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
                AlterTableAction::SetDefault { column, value } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(column);
                    self.space();
                    self.kw("SET");
                    self.space();
                    self.kw("DEFAULT");
                    self.space();
                    self.expr(value);
                }
                AlterTableAction::DropDefault { column } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(column);
                    self.space();
                    self.kw("DROP");
                    self.space();
                    self.kw("DEFAULT");
                }
                AlterTableAction::SetNotNull { column } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(column);
                    self.space();
                    self.kw("SET");
                    self.space();
                    self.kw("NOT");
                    self.space();
                    self.kw("NULL");
                }
                AlterTableAction::DropNotNull { column } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(column);
                    self.space();
                    self.kw("DROP");
                    self.space();
                    self.kw("NOT");
                    self.space();
                    self.kw("NULL");
                }
                AlterTableAction::AlterColumnType {
                    column,
                    type_name,
                    using,
                } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(column);
                    self.space();
                    self.kw("TYPE");
                    self.space();
                    self.type_name(type_name);
                    if let Some(using) = using {
                        self.space();
                        self.kw("USING");
                        self.space();
                        self.expr(using);
                    }
                }
                AlterTableAction::AddConstraint(constraint) => {
                    self.kw("ADD");
                    self.space();
                    self.table_constraint(constraint);
                }
                AlterTableAction::ValidateConstraint { if_exists, name } => {
                    self.kw("VALIDATE");
                    self.space();
                    self.kw("CONSTRAINT");
                    self.space();
                    if *if_exists {
                        self.kw("IF");
                        self.space();
                        self.kw("EXISTS");
                        self.space();
                    }
                    self.ident(name);
                }
                AlterTableAction::OwnerTo(role) => {
                    self.kw("OWNER");
                    self.space();
                    self.kw("TO");
                    self.space();
                    self.ident(role);
                }
                AlterTableAction::RowSecurity(action) => {
                    match action.enable {
                        Some(true) => {
                            self.kw("ENABLE");
                            self.space();
                            self.kw("ROW");
                            self.space();
                            self.kw("LEVEL");
                            self.space();
                            self.kw("SECURITY");
                        }
                        Some(false) => {
                            self.kw("DISABLE");
                            self.space();
                            self.kw("ROW");
                            self.space();
                            self.kw("LEVEL");
                            self.space();
                            self.kw("SECURITY");
                        }
                        None => {}
                    }
                    match action.force {
                        Some(true) => {
                            if action.enable.is_some() {
                                self.push_char(' ');
                            }
                            self.kw("FORCE");
                            self.space();
                            self.kw("ROW");
                            self.space();
                            self.kw("LEVEL");
                            self.space();
                            self.kw("SECURITY");
                        }
                        Some(false) => {
                            if action.enable.is_some() {
                                self.push_char(' ');
                            }
                            self.kw("NO");
                            self.space();
                            self.kw("FORCE");
                            self.space();
                            self.kw("ROW");
                            self.space();
                            self.kw("LEVEL");
                            self.space();
                            self.kw("SECURITY");
                        }
                        None => {}
                    }
                }
                AlterTableAction::EnableTrigger { target, mode } => {
                    match mode {
                        TriggerFireMode::Origin => {
                            self.kw("ENABLE");
                        }
                        TriggerFireMode::Disabled => {
                            self.kw("DISABLE");
                        }
                        TriggerFireMode::Replica => {
                            self.kw("ENABLE");
                            self.space();
                            self.kw("REPLICA");
                        }
                        TriggerFireMode::Always => {
                            self.kw("ENABLE");
                            self.space();
                            self.kw("ALWAYS");
                        }
                    }
                    self.space();
                    self.kw("TRIGGER");
                    self.space();
                    match target {
                        TriggerTarget::Name(name) => self.ident(name),
                        TriggerTarget::All => self.kw("ALL"),
                        TriggerTarget::User => self.kw("USER"),
                    }
                }
                AlterTableAction::AttachPartition { partition, bound } => {
                    self.kw("ATTACH");
                    self.space();
                    self.kw("PARTITION");
                    self.space();
                    self.object_name(partition);
                    self.space();
                    if *bound == PartitionBound::Default {
                        if alter.object_kind == "TABLE" {
                            self.kw("DEFAULT");
                        }
                    } else {
                        self.kw("FOR");
                        self.space();
                        self.kw("VALUES");
                        self.space();
                        self.partition_bound(bound);
                    }
                }
                AlterTableAction::DetachPartition {
                    partition,
                    concurrently,
                    finalize,
                } => {
                    self.kw("DETACH");
                    self.space();
                    self.kw("PARTITION");
                    self.space();
                    self.object_name(partition);
                    if *concurrently {
                        self.space();
                        self.kw("CONCURRENTLY");
                    }
                    if *finalize {
                        self.space();
                        self.kw("FINALIZE");
                    }
                }
                AlterTableAction::DropConstraint {
                    if_exists,
                    name,
                    cascade,
                } => {
                    self.kw("DROP");
                    self.space();
                    self.kw("CONSTRAINT");
                    self.space();
                    if *if_exists {
                        self.kw("IF");
                        self.space();
                        self.kw("EXISTS");
                        self.space();
                    }
                    self.ident(name);
                    if *cascade {
                        self.space();
                        self.kw("CASCADE");
                    }
                }
                AlterTableAction::SetStorageParameters(parameters) => {
                    self.kw("SET");
                    self.space();
                    self.push_char('(');
                    for (parameter_index, parameter) in parameters.iter().enumerate() {
                        if parameter_index > 0 {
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
                AlterTableAction::ClusterOn(index) => {
                    self.kw("CLUSTER");
                    self.space();
                    self.kw("ON");
                    self.space();
                    self.ident(index);
                }
                AlterTableAction::SetWithoutCluster => {
                    self.kw("SET");
                    self.space();
                    self.kw("WITHOUT");
                    self.space();
                    self.kw("CLUSTER");
                }
                AlterTableAction::ReplicaIdentity { kind, index } => {
                    self.kw("REPLICA");
                    self.space();
                    self.kw("IDENTITY");
                    self.space();
                    self.push(kind);
                    if let Some(index) = index {
                        self.space();
                        self.object_name(index);
                    }
                }
                AlterTableAction::Inherit(parent) => {
                    self.kw("INHERIT");
                    self.space();
                    self.object_name(parent);
                }
                AlterTableAction::NoInherit(parent) => {
                    self.kw("NO");
                    self.space();
                    self.kw("INHERIT");
                    self.space();
                    self.object_name(parent);
                }
                AlterTableAction::SetStatistics { column, value } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(column);
                    self.space();
                    self.kw("SET");
                    self.space();
                    self.kw("STATISTICS");
                    self.space();
                    self.expr(value);
                }
                AlterTableAction::SetStorage { column, value } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(column);
                    self.space();
                    self.kw("SET");
                    self.space();
                    self.kw("STORAGE");
                    self.space();
                    self.push(value);
                }
                AlterTableAction::SetCompression { column, value } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(column);
                    self.space();
                    self.kw("SET");
                    self.space();
                    self.kw("COMPRESSION");
                    self.space();
                    self.push(value);
                }
                AlterTableAction::AddIdentity { column, always } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(column);
                    self.space();
                    self.kw("ADD");
                    self.space();
                    self.kw("GENERATED");
                    self.space();
                    if *always {
                        self.kw("ALWAYS");
                    } else {
                        self.kw("BY");
                        self.space();
                        self.kw("DEFAULT");
                    }
                    self.space();
                    self.kw("AS");
                    self.space();
                    self.kw("IDENTITY");
                }
                AlterTableAction::AlterConstraint { name, attributes } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("CONSTRAINT");
                    self.space();
                    self.ident(name);
                    if !attributes.is_empty() {
                        self.space();
                        self.push(attributes);
                    }
                }
                AlterTableAction::RenameConstraint { old, new } => {
                    self.kw("RENAME");
                    self.space();
                    self.kw("CONSTRAINT");
                    self.space();
                    self.ident(old);
                    self.space();
                    self.kw("TO");
                    self.space();
                    self.ident(new);
                }
                AlterTableAction::SetLogged(logged) => {
                    self.kw("SET");
                    self.space();
                    self.kw(if *logged { "LOGGED" } else { "UNLOGGED" });
                }
                AlterTableAction::SetSchema(schema) => {
                    self.kw("SET");
                    self.space();
                    self.kw("SCHEMA");
                    self.space();
                    self.ident(schema);
                }
                AlterTableAction::SetTablespace(tablespace) => {
                    self.kw("SET");
                    self.space();
                    self.kw("TABLESPACE");
                    self.space();
                    self.object_name(tablespace);
                }
                AlterTableAction::SetAccessMethod(method) => {
                    self.kw("SET");
                    self.space();
                    self.kw("ACCESS");
                    self.space();
                    self.kw("METHOD");
                    self.space();
                    if let Some(method) = method {
                        self.ident(method);
                    } else {
                        self.kw("DEFAULT");
                    }
                }
                AlterTableAction::ResetStorageParameters(parameters) => {
                    self.kw("RESET");
                    self.space();
                    self.push_char('(');
                    for (index, parameter) in parameters.iter().enumerate() {
                        if index > 0 {
                            self.push(", ");
                        }
                        self.ident(&parameter.name);
                        if !matches!(parameter.value.kind, ExprKind::Default) {
                            self.space();
                            self.push_char('=');
                            self.space();
                            self.loose_value(&parameter.value);
                        }
                    }
                    self.push_char(')');
                }
                AlterTableAction::DropIdentity { column, if_exists } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(column);
                    self.space();
                    self.kw("DROP");
                    self.space();
                    self.kw("IDENTITY");
                    if *if_exists {
                        self.space();
                        self.kw("IF");
                        self.space();
                        self.kw("EXISTS");
                    }
                }
                AlterTableAction::ResetColumnStorageParameters { column, parameters } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(column);
                    self.space();
                    self.kw("RESET");
                    self.space();
                    self.push_char('(');
                    for (index, parameter) in parameters.iter().enumerate() {
                        if index > 0 {
                            self.push(", ");
                        }
                        self.ident(&parameter.name);
                        if !matches!(parameter.value.kind, ExprKind::Default) {
                            self.space();
                            self.push_char('=');
                            self.space();
                            self.loose_value(&parameter.value);
                        }
                    }
                    self.push_char(')');
                }
                AlterTableAction::SetGenerated { column, always } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(column);
                    self.space();
                    self.kw("SET");
                    self.space();
                    self.kw("GENERATED");
                    self.space();
                    if *always {
                        self.kw("ALWAYS");
                    } else {
                        self.kw("BY");
                        self.space();
                        self.kw("DEFAULT");
                    }
                }
                AlterTableAction::SetExpression { column, expr } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(column);
                    self.space();
                    self.kw("SET");
                    self.space();
                    self.kw("EXPRESSION");
                    self.space();
                    self.kw("AS");
                    self.space();
                    self.push_char('(');
                    self.expr(expr);
                    self.push_char(')');
                }
                AlterTableAction::DropExpression { column, if_exists } => {
                    self.kw("ALTER");
                    self.space();
                    self.kw("COLUMN");
                    self.space();
                    self.ident(column);
                    self.space();
                    self.kw("DROP");
                    self.space();
                    self.kw("EXPRESSION");
                    if *if_exists {
                        self.space();
                        self.kw("IF");
                        self.space();
                        self.kw("EXISTS");
                    }
                }
            }
        }
    }

    fn truncate_stmt(&mut self, truncate: &TruncateStmt) {
        self.kw("TRUNCATE");
        self.space();
        self.kw("TABLE");
        self.space();
        if truncate.if_exists {
            self.kw("IF");
            self.space();
            self.kw("EXISTS");
            self.space();
        }
        for (index, table) in truncate.tables.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            if truncate.only {
                self.kw("ONLY");
                self.space();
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

    fn lock_stmt(&mut self, lock: &LockStmt) {
        self.kw("LOCK");
        self.space();
        self.kw("TABLE");
        self.space();
        for (index, table) in lock.tables.iter().enumerate() {
            if index > 0 {
                self.push(", ");
            }
            self.object_name(table);
        }
        if let Some(mode) = lock.mode {
            self.space();
            self.kw("IN");
            self.space();
            // Mode names are multi-word; emit as keywords.
            for (i, word) in mode.as_str().split_whitespace().enumerate() {
                if i > 0 {
                    self.space();
                }
                self.kw(word);
            }
            self.space();
            self.kw("MODE");
        }
        if lock.nowait {
            self.space();
            self.kw("NOWAIT");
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
        if set.value == SetValue::Reset {
            self.kw("RESET");
            self.space();
            self.spaced_word_name(&set.name);
            return;
        }
        self.kw("SET");
        self.space();
        if set.local {
            self.kw("LOCAL");
            self.space();
        }
        let is_role = set.name.parts.len() == 1 && set.name.parts[0].value == "role";
        let is_session_authorization = set.name.parts.len() == 2
            && set.name.parts[0].value == "session"
            && set.name.parts[1].value == "authorization";
        if is_role || is_session_authorization {
            if is_role {
                self.kw("ROLE");
            } else {
                self.kw("SESSION");
                self.space();
                self.kw("AUTHORIZATION");
            }
            self.space();
            self.set_value(&set.value);
            return;
        }
        self.spaced_word_name(&set.name);
        self.space();
        self.kw("TO");
        self.space();
        self.set_value(&set.value);
    }

    fn set_value(&mut self, value: &SetValue) {
        match value {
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
            SetValue::Reset => self.kw("DEFAULT"),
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
        if copy.binary {
            self.kw("BINARY");
            self.space();
        }
        if let Some(query) = &copy.query {
            self.push_char('(');
            self.push(&self.compact_select_text(query));
            self.push_char(')');
        } else if let Some(statement) = &copy.statement {
            self.push_char('(');
            self.statement(statement);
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
        if let Some(where_clause) = &copy.where_clause {
            self.space();
            self.kw("WHERE");
            self.space();
            self.expr(where_clause);
        }
        if let Some(data) = &copy.data {
            self.push_char(';');
            self.newline();
            self.push(data);
            if !data.is_empty() && !data.ends_with('\n') {
                self.newline();
            }
            self.push("\\.");
            self.newline();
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

    fn load_stmt(&mut self, load: &LoadStmt) {
        self.kw("LOAD");
        self.space();
        self.string_literal(&load.filename);
    }

    fn discard_stmt(&mut self, discard: &DiscardStmt) {
        self.kw("DISCARD");
        self.space();
        match discard.kind {
            DiscardKind::All => self.kw("ALL"),
            DiscardKind::Plans => self.kw("PLANS"),
            DiscardKind::Sequences => self.kw("SEQUENCES"),
            DiscardKind::Temp => self.kw("TEMP"),
        }
    }

    fn listen_stmt(&mut self, listen: &ListenStmt) {
        self.kw("LISTEN");
        self.space();
        self.ident(&listen.channel);
    }

    fn unlisten_stmt(&mut self, unlisten: &UnlistenStmt) {
        self.kw("UNLISTEN");
        self.space();
        match &unlisten.target {
            UnlistenTarget::All => self.push("*"),
            UnlistenTarget::Channel(name) => self.ident(name),
        }
    }

    fn notify_stmt(&mut self, notify: &NotifyStmt) {
        self.kw("NOTIFY");
        self.space();
        self.ident(&notify.channel);
        if let Some(payload) = &notify.payload {
            self.push(", ");
            self.string_literal(payload);
        }
    }

    fn cluster_stmt(&mut self, cluster: &ClusterStmt) {
        self.kw("CLUSTER");
        if cluster.verbose {
            self.space();
            self.kw("VERBOSE");
        }
        if let Some(table) = &cluster.table {
            self.space();
            self.object_name(table);
        }
        if let Some(index) = &cluster.index {
            self.space();
            self.kw("USING");
            self.space();
            self.object_name(index);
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

    fn reindex_stmt(&mut self, reindex: &ReindexStmt) {
        self.kw("REINDEX");
        if let Some(target) = reindex.target {
            self.space();
            self.kw(match target {
                ReindexTarget::Index => "INDEX",
                ReindexTarget::Table => "TABLE",
                ReindexTarget::Schema => "SCHEMA",
                ReindexTarget::Database => "DATABASE",
                ReindexTarget::System => "SYSTEM",
            });
        }
        if let Some(name) = &reindex.name {
            self.space();
            self.object_name(name);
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
        if let Some(arguments) = &comment.arguments {
            self.push_char('(');
            for (index, argument) in arguments.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.type_name(argument);
            }
            self.push_char(')');
        }
        if let Some(on_object) = &comment.on_object {
            self.space();
            self.kw("ON");
            self.space();
            self.object_name(on_object);
        }
        self.space();
        self.kw("IS");
        self.space();
        match &comment.comment {
            Some(text) => self.string_literal(text),
            None => self.kw("NULL"),
        }
    }

    fn declare_stmt(&mut self, declare: &DeclareStmt) {
        self.kw("DECLARE");
        self.space();
        self.ident(&declare.name);
        for option in &declare.options {
            self.space();
            self.push(option);
        }
        self.space();
        self.kw("CURSOR");
        self.space();
        self.kw("FOR");
        self.space();
        self.select_stmt(&declare.query);
    }

    fn cursor_stmt(&mut self, cursor: &CursorStmt) {
        self.push(&cursor.command);
        if let Some(direction) = &cursor.direction {
            self.space();
            self.push(direction);
        }
        self.space();
        match &cursor.name {
            Some(name) => self.ident(name),
            None => self.kw("ALL"),
        }
    }

    fn do_stmt(&mut self, do_stmt: &DoStmt) {
        self.kw("DO");
        self.space();
        self.string_literal(&do_stmt.code);
        if let Some(language) = &do_stmt.language {
            self.space();
            self.kw("LANGUAGE");
            self.space();
            self.ident(language);
        }
    }

    fn call_stmt(&mut self, call: &CallStmt) {
        self.kw("CALL");
        self.space();
        self.word_object_name(&call.name);
        self.push_char('(');
        self.expr_list(&call.args);
        self.push_char(')');
    }

    fn create_database_stmt(&mut self, create: &CreateDatabaseStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("DATABASE");
        self.space();
        self.ident(&create.name);
        for option in &create.options {
            self.space();
            self.ident(&option.name);
            if !matches!(option.value.kind, ExprKind::Default) {
                self.space();
                self.loose_value(&option.value);
            }
        }
    }

    fn create_tablespace_stmt(&mut self, create: &CreateTablespaceStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("TABLESPACE");
        self.space();
        self.ident(&create.name);
        if let Some(owner) = &create.owner {
            self.space();
            self.kw("OWNER");
            self.space();
            self.ident(owner);
        }
        if let Some(location) = &create.location {
            self.space();
            self.kw("LOCATION");
            self.space();
            self.string_literal(location);
        }
        if !create.options.is_empty() {
            self.space();
            self.kw("WITH");
            self.space();
            self.push_char('(');
            for (index, option) in create.options.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.ident(&option.name);
                self.space();
                self.push_char('=');
                self.space();
                self.loose_value(&option.value);
            }
            self.push_char(')');
        }
    }

    fn create_foreign_data_wrapper_stmt(&mut self, create: &CreateForeignDataWrapperStmt) {
        self.kw("CREATE");
        self.space();
        self.kw("FOREIGN");
        self.space();
        self.kw("DATA");
        self.space();
        self.kw("WRAPPER");
        self.space();
        self.ident(&create.name);
        if let Some(handler) = &create.handler {
            self.space();
            self.kw("HANDLER");
            self.space();
            self.object_name(handler);
        }
        if let Some(validator) = &create.validator {
            self.space();
            self.kw("VALIDATOR");
            self.space();
            self.object_name(validator);
        }
        if !create.options.is_empty() {
            self.space();
            self.kw("OPTIONS");
            self.space();
            self.push_char('(');
            for (index, option) in create.options.iter().enumerate() {
                if index > 0 {
                    self.push(", ");
                }
                self.ident(&option.name);
                self.space();
                self.loose_value(&option.value);
            }
            self.push_char(')');
        }
    }
}
