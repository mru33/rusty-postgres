//! Recursive-descent parser for the PostgreSQL dialect.
//!
//! [`parse_sql`] lexes the input and parses it into a `Vec` of
//! [`Statement`]s separated by semicolons. The parser is purely syntactic: it
//! builds the raw tree in [`crate::ast`] without resolving types, names or
//! functions.
//!
//! Expression precedence follows PostgreSQL's grammar:
//!
//! ```text
//! OR
//! AND
//! NOT
//! IS [NOT] NULL / TRUE / FALSE / UNKNOWN / DISTINCT FROM
//! = <> != < <= > >=
//! BETWEEN / IN / LIKE / ILIKE / SIMILAR
//! any other operator (~~, ||, @>, ...)
//! + -
//! * / %
//! ^
//! AT TIME ZONE / AT LOCAL
//! COLLATE
//! unary + -
//! ::  [ ]  .
//! ```
//!
//! Notably `^` is left-associative and binds *less* tightly than unary minus,
//! so `-2^2` parses as `(-2)^2`, matching PostgreSQL.
//!
//! Errors are reported as [`ParseError`] with a byte position and the text of
//! the offending token; the parser never panics on malformed input.

use std::fmt;

use crate::ast::*;
use crate::diagnostic::{Diagnostic, SpanLabel};
use crate::lexer::{Keyword, LexError, Punct, Token, TokenKind, lex};
use crate::span::Span;

/// A parse (or lexing) error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// Human-readable description of the problem.
    pub message: String,
    /// Byte offset in the SQL text where the problem was detected.
    pub position: usize,
    /// Text of the offending token, or a snippet of the input for lexical
    /// errors. Empty at end of input.
    pub near: String,
}

impl ParseError {
    /// Creates a new parse error.
    #[must_use]
    pub fn new(message: impl Into<String>, position: usize, near: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            position,
            near: near.into(),
        }
    }

    fn from_lex(error: &LexError, sql: &str) -> Self {
        let near: String = sql
            .get(error.position..)
            .unwrap_or("")
            .chars()
            .take(20)
            .collect();
        Self {
            message: error.message.clone(),
            position: error.position,
            near,
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.near.is_empty() {
            write!(f, "{} at end of input", self.message)
        } else {
            write!(f, "{} at or near \"{}\"", self.message, self.near)
        }
    }
}

impl std::error::Error for ParseError {}

/// The maximum number of errors recorded by [`parse_sql_recover`] before it
/// stops parsing.
pub const ERROR_BUDGET: usize = 20;

/// The result of error-recovering parsing.
#[derive(Debug, Clone, PartialEq)]
pub struct ParseResult {
    /// The parsed statements, including [`Statement::Error`] placeholders.
    pub statements: Vec<Statement>,
    /// All recorded diagnostics.
    pub diagnostics: Vec<Diagnostic>,
}

/// Parses zero or more `;`-separated SQL statements.
///
/// # Errors
///
/// Returns a [`ParseError`] for the first lexical or syntactic error, with its
/// byte position in `sql`.
pub fn parse_sql(sql: &str) -> Result<Vec<Statement>, ParseError> {
    let mut statements = Vec::new();
    let mut rest = sql;
    let mut offset = 0usize;
    loop {
        if let Some(split) = split_inline_copy_data(rest) {
            let mut prefix = {
                let tokens = lex_with_offset(split.prefix, sql, offset)?;
                Parser::new(tokens, sql, false).parse_statements()?
            };
            attach_copy_data(&mut prefix, split.data);
            statements.append(&mut prefix);
            offset += split.suffix_offset;
            rest = split.suffix;
            continue;
        }
        let tokens = lex_with_offset(rest, sql, offset)?;
        statements.append(&mut Parser::new(tokens, sql, false).parse_statements()?);
        return Ok(statements);
    }
}

/// Parses SQL while recovering from errors.
///
/// A failed statement becomes a [`Statement::Error`] node, the parser
/// synchronizes at a statement boundary and continues. Failed select targets
/// become [`ExprKind::Error`] nodes. At most [`ERROR_BUDGET`] errors are
/// recorded, followed by a final "too many errors" diagnostic.
/// Lexical errors, including invalid Unicode string escapes, stop parsing.
#[must_use]
pub fn parse_sql_recover(sql: &str) -> ParseResult {
    if let Some(split) = split_inline_copy_data(sql) {
        let mut result = match lex_with_offset(split.prefix, sql, 0) {
            Ok(tokens) => Parser::new(tokens, sql, true).parse_statements_recover(),
            Err(error) => {
                return ParseResult {
                    statements: Vec::new(),
                    diagnostics: vec![Diagnostic::from(error).with_source(sql)],
                };
            }
        };
        attach_copy_data(&mut result.statements, split.data);
        match lex_with_offset(split.suffix, sql, split.suffix_offset) {
            Ok(tokens) => {
                let mut suffix = Parser::new(tokens, sql, true).parse_statements_recover();
                result.statements.append(&mut suffix.statements);
                result.diagnostics.append(&mut suffix.diagnostics);
            }
            Err(error) => result
                .diagnostics
                .push(Diagnostic::from(error).with_source(sql)),
        }
        return result;
    }
    match lex_with_offset(sql, sql, 0) {
        Err(error) => ParseResult {
            statements: Vec::new(),
            diagnostics: vec![Diagnostic::from(error).with_source(sql)],
        },
        Ok(tokens) => Parser::new(tokens, sql, true).parse_statements_recover(),
    }
}

struct InlineCopyData<'a> {
    prefix: &'a str,
    data: String,
    suffix: &'a str,
    suffix_offset: usize,
}

fn split_inline_copy_data(sql: &str) -> Option<InlineCopyData<'_>> {
    let lower = sql.to_ascii_lowercase();
    let needle = "from stdin";
    let mut search = 0usize;
    loop {
        let position = lower.get(search..)?.find(needle)? + search;
        let statement_start = lower[..position].rfind(';').map_or(0, |index| index + 1);
        if lower[statement_start..position].contains("copy") {
            let semicolon = sql.get(position..)?.find(';')? + position;
            let newline = sql.get(semicolon..)?.find('\n')? + semicolon;
            let data_start = newline + 1;
            let mut line_start = data_start;
            while line_start <= sql.len() {
                let line_end = sql
                    .get(line_start..)?
                    .find('\n')
                    .map_or(sql.len(), |index| line_start + index);
                let line = sql.get(line_start..line_end)?;
                if line.trim_end_matches('\r') == "\\." {
                    let terminator_end = if line_end < sql.len() {
                        line_end + 1
                    } else {
                        line_end
                    };
                    return Some(InlineCopyData {
                        prefix: &sql[..data_start],
                        data: sql.get(data_start..line_start)?.to_string(),
                        suffix: &sql[terminator_end..],
                        suffix_offset: terminator_end,
                    });
                }
                if line_end >= sql.len() {
                    break;
                }
                line_start = line_end + 1;
            }
            return None;
        }
        search = position + needle.len();
    }
}

fn lex_with_offset(text: &str, source: &str, offset: usize) -> Result<Vec<Token>, ParseError> {
    let mut tokens = lex(text).map_err(|mut error| {
        error.position += offset;
        ParseError::from_lex(&error, source)
    })?;
    if offset > 0 {
        for token in &mut tokens {
            token.span.start += offset;
            token.span.end += offset;
        }
    }
    resolve_unicode_strings(tokens)
}

fn resolve_unicode_strings(tokens: Vec<Token>) -> Result<Vec<Token>, ParseError> {
    if !tokens
        .iter()
        .any(|token| matches!(token.kind, TokenKind::UnicodeString(_)))
    {
        return Ok(tokens);
    }

    // PostgreSQL resolves UESCAPE before grammar rules classify string tokens.
    let mut resolved = Vec::with_capacity(tokens.len());
    let mut tokens = tokens.into_iter().peekable();
    while let Some(mut token) = tokens.next() {
        if let TokenKind::UnicodeString(raw) = &token.kind {
            let mut escape = '\\';
            if matches!(tokens.peek().map(|t| &t.kind), Some(TokenKind::Ident(word)) if word == "uescape")
            {
                tokens.next();
                let Some(escape_token) = tokens.next() else {
                    return Err(ParseError::new(
                        "UESCAPE must be followed by a simple string literal",
                        token.span.end,
                        "",
                    ));
                };
                let TokenKind::String(text) = &escape_token.kind else {
                    return Err(ParseError::new(
                        "UESCAPE must be followed by a simple string literal",
                        escape_token.span.start,
                        escape_token.describe(),
                    ));
                };
                let mut chars = text.chars();
                escape = match (chars.next(), chars.next()) {
                    (Some(c), None)
                        if c.is_ascii()
                            && !c.is_ascii_hexdigit()
                            && !matches!(c, '+' | '\'' | '"')
                            && !c.is_whitespace() =>
                    {
                        c
                    }
                    _ => {
                        return Err(ParseError::new(
                            "invalid Unicode escape character",
                            escape_token.span.start,
                            escape_token.describe(),
                        ));
                    }
                };
                token.span.end = escape_token.span.end;
            }
            let decoded = decode_unicode_escapes(raw, escape).map_err(|message| {
                ParseError::new(message, token.span.start, token.describe())
            })?;
            token.kind = TokenKind::String(decoded);
        }
        resolved.push(token);
    }
    Ok(resolved)
}

fn attach_copy_data(statements: &mut [Statement], data: String) {
    for statement in statements.iter_mut().rev() {
        if let Statement::Copy(copy) = statement {
            if copy.data.is_none() {
                copy.data = Some(data);
            }
            return;
        }
    }
}

struct Parser<'a> {
    tokens: Vec<Token>,
    index: usize,
    prev_end: usize,
    source: &'a str,
    recovering: bool,
    diagnostics: Vec<Diagnostic>,
    error_budget: usize,
    too_many_errors: bool,
    stop_at_json_absent: bool,
}

impl<'a> Parser<'a> {
    fn new(tokens: Vec<Token>, source: &'a str, recovering: bool) -> Self {
        Self {
            tokens,
            index: 0,
            prev_end: 0,
            source,
            recovering,
            diagnostics: Vec::new(),
            error_budget: ERROR_BUDGET,
            too_many_errors: false,
            stop_at_json_absent: false,
        }
    }

    // -- token access ------------------------------------------------------

    fn peek(&self) -> &Token {
        &self.tokens[self.index.min(self.tokens.len() - 1)]
    }

    fn token_at(&self, offset: usize) -> &Token {
        &self.tokens[(self.index + offset).min(self.tokens.len() - 1)]
    }

    fn advance(&mut self) -> Token {
        let idx = self.index.min(self.tokens.len() - 1);
        let dummy = Token {
            kind: TokenKind::Eof,
            span: Span::empty(self.prev_end),
        };
        let token = std::mem::replace(&mut self.tokens[idx], dummy);
        self.prev_end = token.span.end;
        if self.index + 1 < self.tokens.len() {
            self.index += 1;
        }
        token
    }

    fn bump(&mut self) {
        let idx = self.index.min(self.tokens.len() - 1);
        self.prev_end = self.tokens[idx].span.end;
        if self.index + 1 < self.tokens.len() {
            self.index += 1;
        }
    }

    fn span_from(&self, start: usize) -> Span {
        Span::new(start, self.prev_end.max(start))
    }

    fn peek_keyword(&self) -> Option<Keyword> {
        match self.peek().kind {
            TokenKind::Keyword(keyword) => Some(keyword),
            _ => None,
        }
    }

    fn check_keyword(&self, keyword: Keyword) -> bool {
        self.peek_keyword() == Some(keyword)
    }

    fn eat_keyword(&mut self, keyword: Keyword) -> bool {
        if self.check_keyword(keyword) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect_keyword(&mut self, keyword: Keyword) -> Result<Token, ParseError> {
        if self.check_keyword(keyword) {
            Ok(self.advance())
        } else {
            Err(self.syntax_error())
        }
    }

    fn peek_word(&self) -> Option<String> {
        self.word_at(0)
    }

    fn word_at(&self, offset: usize) -> Option<String> {
        match &self.token_at(offset).kind {
            TokenKind::Ident(value) => Some(value.clone()),
            TokenKind::Keyword(keyword) => Some(keyword.as_str().to_ascii_lowercase()),
            _ => None,
        }
    }

    fn word_eq_at(&self, offset: usize, word: &str) -> bool {
        match &self.token_at(offset).kind {
            TokenKind::Ident(value) => value == word,
            TokenKind::Keyword(keyword) => keyword.as_str().eq_ignore_ascii_case(word),
            _ => false,
        }
    }

    fn check_word(&self, word: &str) -> bool {
        self.word_eq_at(0, word)
    }

    fn eat_word(&mut self, word: &str) -> bool {
        if self.check_word(word) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect_word(&mut self, word: &str) -> Result<Token, ParseError> {
        if self.check_word(word) {
            Ok(self.advance())
        } else {
            Err(self.syntax_error())
        }
    }

    fn check_punct(&self, punct: Punct) -> bool {
        matches!(self.peek().kind, TokenKind::Punct(actual) if actual == punct)
    }

    fn eat_punct(&mut self, punct: Punct) -> bool {
        if self.check_punct(punct) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect_punct(&mut self, punct: Punct) -> Result<Token, ParseError> {
        if self.check_punct(punct) {
            Ok(self.advance())
        } else {
            Err(self.syntax_error())
        }
    }

    fn peek_operator(&self) -> Option<String> {
        match &self.peek().kind {
            TokenKind::Operator(text) => Some(text.clone()),
            _ => None,
        }
    }

    fn check_operator(&self, text: &str) -> bool {
        matches!(&self.peek().kind, TokenKind::Operator(actual) if actual == text)
    }

    fn eat_operator(&mut self, text: &str) -> bool {
        if self.check_operator(text) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn is_ident_like(&self, offset: usize) -> bool {
        matches!(
            self.token_at(offset).kind,
            TokenKind::Ident(_) | TokenKind::QuotedIdent(_)
        )
    }

    fn is_word_like(&self, offset: usize) -> bool {
        matches!(
            self.token_at(offset).kind,
            TokenKind::Ident(_) | TokenKind::QuotedIdent(_) | TokenKind::Keyword(_)
        )
    }

    fn at_end(&self) -> bool {
        matches!(self.peek().kind, TokenKind::Eof) || self.check_punct(Punct::Semicolon)
    }

    fn syntax_error(&self) -> ParseError {
        let token = self.peek();
        ParseError::new("syntax error", token.span.start, token.describe())
    }

    // -- common productions ------------------------------------------------

    fn parse_ident(&mut self) -> Result<Ident, ParseError> {
        let token = self.peek().clone();
        match token.kind {
            TokenKind::Ident(value) => {
                self.bump();
                Ok(Ident {
                    value,
                    quoted: false,
                    span: token.span,
                })
            }
            TokenKind::QuotedIdent(value) => {
                self.bump();
                Ok(Ident {
                    value,
                    quoted: true,
                    span: token.span,
                })
            }
            _ => Err(self.syntax_error()),
        }
    }

    /// Accepts an identifier or a keyword, used for settings and object kinds.
    fn parse_word_ident(&mut self) -> Result<Ident, ParseError> {
        let token = self.peek().clone();
        match token.kind {
            TokenKind::Ident(value) => {
                self.bump();
                Ok(Ident {
                    value,
                    quoted: false,
                    span: token.span,
                })
            }
            TokenKind::QuotedIdent(value) => {
                self.bump();
                Ok(Ident {
                    value,
                    quoted: true,
                    span: token.span,
                })
            }
            TokenKind::Keyword(keyword) => {
                self.bump();
                Ok(Ident {
                    value: keyword.as_str().to_ascii_lowercase(),
                    quoted: false,
                    span: token.span,
                })
            }
            _ => Err(self.syntax_error()),
        }
    }

    fn parse_object_name(&mut self) -> Result<ObjectName, ParseError> {
        let start = self.peek().span.start;
        let mut parts = vec![self.parse_name_ident()?];
        while self.eat_punct(Punct::Dot) {
            parts.push(self.parse_word_ident()?);
        }
        Ok(ObjectName {
            parts,
            span: self.span_from(start),
        })
    }

    /// Parses an identifier or a keyword that PostgreSQL also accepts as an
    /// object name in this position.
    fn parse_name_ident(&mut self) -> Result<Ident, ParseError> {
        match self.peek().kind {
            TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => self.parse_ident(),
            TokenKind::Keyword(keyword) if keyword_can_be_name(keyword) => self.parse_word_ident(),
            _ => Err(self.syntax_error()),
        }
    }

    fn parse_word_object_name(&mut self) -> Result<ObjectName, ParseError> {
        let start = self.peek().span.start;
        let mut parts = vec![self.parse_word_ident()?];
        while self.eat_punct(Punct::Dot) {
            parts.push(self.parse_word_ident()?);
        }
        Ok(ObjectName {
            parts,
            span: self.span_from(start),
        })
    }

    fn parse_ident_list(&mut self) -> Result<Vec<Ident>, ParseError> {
        let mut items = vec![self.parse_name_ident()?];
        while self.eat_punct(Punct::Comma) {
            items.push(self.parse_name_ident()?);
        }
        Ok(items)
    }

    fn parse_expr_list(&mut self) -> Result<Vec<Expr>, ParseError> {
        let mut items = vec![self.parse_expr()?];
        while self.eat_punct(Punct::Comma) {
            items.push(self.parse_expr()?);
        }
        Ok(items)
    }

    fn parse_string(&mut self) -> Result<String, ParseError> {
        let token = self.peek().clone();
        match token.kind {
            TokenKind::String(value) => {
                self.bump();
                Ok(value)
            }
            _ => Err(self.syntax_error()),
        }
    }

    /// Parses one `CREATE TRIGGER ... EXECUTE FUNCTION f(arg, ...)` argument.
    ///
    /// PostgreSQL accepts a string literal, an identifier (folded to lower
    /// case when unquoted), a keyword, or a numeric literal; all are passed
    /// to the trigger function as text.
    fn parse_trigger_func_arg(&mut self) -> Result<String, ParseError> {
        let token = self.peek().clone();
        match token.kind {
            TokenKind::String(value)
            | TokenKind::Ident(value)
            | TokenKind::QuotedIdent(value)
            | TokenKind::Number(value) => {
                self.bump();
                Ok(value)
            }
            TokenKind::Keyword(keyword) => {
                self.bump();
                Ok(keyword.as_str().to_ascii_lowercase())
            }
            _ => Err(self.syntax_error()),
        }
    }

    fn parse_if_not_exists(&mut self) -> Result<bool, ParseError> {
        if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Not)?;
            self.expect_keyword(Keyword::Exists)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_if_exists(&mut self) -> Result<bool, ParseError> {
        if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Exists)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_nulls_order(&mut self) -> Result<Option<NullsOrder>, ParseError> {
        if self.eat_keyword(Keyword::Nulls) {
            if self.eat_keyword(Keyword::First) {
                Ok(Some(NullsOrder::First))
            } else {
                self.expect_keyword(Keyword::Last)?;
                Ok(Some(NullsOrder::Last))
            }
        } else {
            Ok(None)
        }
    }

    fn parse_sort_order(&mut self) -> Option<SortOrder> {
        if self.eat_keyword(Keyword::Asc) {
            Some(SortOrder::Asc)
        } else if self.eat_keyword(Keyword::Desc) {
            Some(SortOrder::Desc)
        } else {
            None
        }
    }

    fn parse_sort_operator(&mut self) -> Result<String, ParseError> {
        match self.peek_operator() {
            Some(text) => {
                self.bump();
                Ok(text)
            }
            None => Err(self.syntax_error()),
        }
    }

    // -- statements --------------------------------------------------------

    fn parse_statements(&mut self) -> Result<Vec<Statement>, ParseError> {
        let mut statements = Vec::new();
        while !matches!(self.peek().kind, TokenKind::Eof) {
            if self.check_punct(Punct::Semicolon) {
                let token = self.advance();
                statements.push(Statement::Empty(token.span));
                continue;
            }
            statements.push(self.parse_statement()?);
            if self.eat_punct(Punct::Semicolon) {
                continue;
            }
            if !matches!(self.peek().kind, TokenKind::Eof) {
                return Err(self.syntax_error());
            }
        }
        Ok(statements)
    }

    fn parse_statements_recover(&mut self) -> ParseResult {
        let mut statements = Vec::new();
        while !matches!(self.peek().kind, TokenKind::Eof) && !self.too_many_errors {
            if self.check_punct(Punct::Semicolon) {
                let token = self.advance();
                statements.push(Statement::Empty(token.span));
                continue;
            }
            let start = self.peek().span.start;
            match self.parse_statement() {
                Ok(statement) => {
                    statements.push(statement);
                    if self.eat_punct(Punct::Semicolon) {
                        continue;
                    }
                    if matches!(self.peek().kind, TokenKind::Eof) {
                        break;
                    }
                    let error = self.syntax_error();
                    self.record_error(error);
                    self.recover_statement();
                }
                Err(error) => {
                    self.record_error(error);
                    statements.push(Statement::Error(self.span_from(start)));
                    self.recover_statement();
                }
            }
        }
        ParseResult {
            statements,
            diagnostics: std::mem::take(&mut self.diagnostics),
        }
    }

    fn record_error(&mut self, error: ParseError) {
        if self.too_many_errors {
            return;
        }
        self.diagnostics
            .push(Diagnostic::from(error).with_source(self.source));
        if self.diagnostics.len() >= self.error_budget {
            self.too_many_errors = true;
            let span = Span::empty(self.peek().span.start);
            self.diagnostics.push(
                Diagnostic::error("54001", "too many errors")
                    .with_span(SpanLabel::primary(span).with_source(self.source)),
            );
        }
    }

    fn recover_statement(&mut self) {
        while !matches!(self.peek().kind, TokenKind::Eof) {
            if self.check_punct(Punct::Semicolon) {
                self.bump();
                return;
            }
            if self.check_punct(Punct::RightParen) {
                self.bump();
                break;
            }
            if matches!(
                self.peek_keyword(),
                Some(
                    Keyword::From
                        | Keyword::Where
                        | Keyword::Group
                        | Keyword::Order
                        | Keyword::Join
                )
            ) {
                self.bump();
                break;
            }
            self.bump();
        }
        if self.check_punct(Punct::Semicolon) {
            self.bump();
        }
    }

    fn synchronize_select_item(&mut self) {
        while !matches!(self.peek().kind, TokenKind::Eof) {
            if self.check_punct(Punct::Comma)
                || self.check_punct(Punct::Semicolon)
                || self.check_punct(Punct::RightParen)
            {
                return;
            }
            if matches!(
                self.peek_keyword(),
                Some(
                    Keyword::From
                        | Keyword::Where
                        | Keyword::Group
                        | Keyword::Order
                        | Keyword::Having
                        | Keyword::Join
                        | Keyword::Limit
                        | Keyword::Offset
                        | Keyword::Union
                        | Keyword::Intersect
                        | Keyword::Except
                )
            ) {
                return;
            }
            self.bump();
        }
    }

    fn parse_statement(&mut self) -> Result<Statement, ParseError> {
        let start = self.peek().span.start;
        if self.check_word("reindex") || self.check_keyword(Keyword::Reindex) {
            return Ok(Statement::Reindex(self.parse_reindex()?));
        }
        if self.check_word("abort") || self.check_word("start") {
            return Ok(Statement::Transaction(self.parse_transaction()?));
        }
        if matches!(
            self.peek_keyword(),
            Some(Keyword::Commit | Keyword::Rollback)
        ) && self.word_eq_at(1, "prepared")
        {
            let commit = self.peek_keyword() == Some(Keyword::Commit);
            let stmt = self.parse_two_phase()?;
            return Ok(if commit {
                Statement::CommitPrepared(stmt)
            } else {
                Statement::RollbackPrepared(stmt)
            });
        }
        if self.check_word("create")
            && (self.word_eq_at(1, "rule")
                || (self.word_eq_at(1, "or")
                    && self.word_eq_at(2, "replace")
                    && self.word_eq_at(3, "rule")))
        {
            return Ok(Statement::Utility(self.parse_utility("CREATE RULE")?));
        }
        if self.check_word("drop") && self.word_eq_at(1, "owned") {
            return Ok(Statement::Utility(self.parse_utility("DROP OWNED")?));
        }

        if self.check_word("reassign") {
            return Ok(Statement::Utility(self.parse_utility("REASSIGN OWNED")?));
        }
        if self.check_word("security") {
            return Ok(Statement::SecurityLabel(self.parse_security_label()?));
        }
        if self.check_word("import") {
            return Ok(Statement::ImportForeignSchema(
                self.parse_import_foreign_schema()?,
            ));
        }
        if self.check_word("grant") {
            return Ok(Statement::Grant(self.parse_grant(start, false)?));
        }
        if self.check_word("revoke") {
            return Ok(Statement::Grant(self.parse_grant(start, true)?));
        }
        if self.check_word("declare") {
            return Ok(Statement::Declare(self.parse_declare()?));
        }
        if self.check_word("call") {
            return Ok(Statement::Call(self.parse_call()?));
        }
        if self.check_word("refresh")
            && self.word_eq_at(1, "materialized")
            && self.word_eq_at(2, "view")
        {
            return Ok(Statement::RefreshMaterializedView(
                self.parse_refresh_materialized_view(start)?,
            ));
        }
        for kind in [
            "checkpoint",
            "reindex",
            "refresh",
        ] {
            if self.check_word(kind) {
                return Ok(Statement::Utility(self.parse_utility(kind)?));
            }
        }
        if self.check_word("load") {
            return Ok(Statement::Load(self.parse_load()?));
        }
        if self.check_word("cluster") {
            return Ok(Statement::Cluster(self.parse_cluster()?));
        }
        if self.check_word("fetch") || self.check_word("move") || self.check_word("close") {
            return Ok(Statement::Cursor(self.parse_cursor_command()?));
        }
        match self.peek_keyword() {
            Some(Keyword::Select | Keyword::Table) => {
                Ok(Statement::Select(self.parse_select_stmt()?))
            }
            Some(Keyword::Insert) => Ok(Statement::Insert(self.parse_insert()?)),
            Some(Keyword::Update) => Ok(Statement::Update(self.parse_update()?)),
            Some(Keyword::Delete) => Ok(Statement::Delete(self.parse_delete()?)),
            Some(Keyword::Merge) => Ok(Statement::Merge(self.parse_merge()?)),
            Some(Keyword::Create) => self.parse_create(start),
            Some(Keyword::Drop) => Ok(Statement::Drop(self.parse_drop(start)?)),
            Some(Keyword::Alter) => match self.word_at(1).as_deref() {
                Some("sequence") => Ok(Statement::AlterSequence(self.parse_alter_sequence(start)?)),
                Some("type") => Ok(Statement::AlterType(self.parse_alter_type(start)?)),
                Some("domain") => Ok(Statement::AlterDomain(self.parse_alter_domain(start)?)),
                Some("role") => Ok(Statement::AlterRole(self.parse_alter_role(start)?)),
                Some("group") => Ok(Statement::Utility(self.parse_utility("ALTER GROUP")?)),
                Some("default") if self.word_eq_at(2, "privileges") => Ok(
                    Statement::AlterDefaultPrivileges(self.parse_alter_default_privileges(start)?),
                ),
                Some("default") => Ok(Statement::Utility(
                    self.parse_utility("ALTER DEFAULT PRIVILEGES")?,
                )),
                Some(
                    "function" | "procedure" | "aggregate" | "routine" | "conversion"
                    | "trigger" | "large",
                ) => Ok(Statement::Utility(self.parse_utility("ALTER")?)),
                Some("foreign") if self.word_eq_at(2, "data") => {
                    Ok(Statement::Utility(self.parse_utility("ALTER")?))
                }
                Some("user") if self.word_eq_at(2, "mapping") => Ok(
                    Statement::AlterUserMapping(self.parse_alter_user_mapping(start)?),
                ),
                Some("user") => Ok(Statement::AlterRole(self.parse_alter_role(start)?)),
                Some("materialized") => Ok(Statement::Utility(
                    self.parse_utility("ALTER MATERIALIZED VIEW")?,
                )),
                Some("database") => Ok(Statement::AlterDatabase(self.parse_alter_database(start)?)),
                Some("tablespace") => Ok(Statement::AlterTablespace(self.parse_alter_tablespace(start)?)),
                Some("collation") => Ok(Statement::AlterCollation(self.parse_alter_collation(start)?)),
                Some("schema") => Ok(Statement::AlterSchema(self.parse_alter_schema(start)?)),
                Some("publication") => Ok(Statement::AlterPublication(
                    self.parse_alter_publication(start)?,
                )),
                Some("subscription") => Ok(Statement::AlterSubscription(
                    self.parse_alter_subscription(start)?,
                )),
                Some("policy") => Ok(Statement::AlterPolicy(self.parse_alter_policy(start)?)),
                Some("text") => Ok(Statement::AlterTextSearch(
                    self.parse_alter_text_search(start)?,
                )),
                Some("extension") => Ok(Statement::AlterExtension(
                    self.parse_alter_extension(start)?,
                )),
                Some("server") => Ok(Statement::AlterServer(self.parse_alter_server(start)?)),
                Some("event") => Ok(Statement::AlterEventTrigger(
                    self.parse_alter_event_trigger(start)?,
                )),
                Some("system") => Ok(Statement::AlterSystem(self.parse_alter_system(start)?)),
                Some("statistics") => Ok(Statement::AlterStatistics(
                    self.parse_alter_statistics(start)?,
                )),
                Some("operator") => Ok(Statement::Utility(self.parse_utility("ALTER")?)),
                _ => Ok(Statement::AlterTable(self.parse_alter_table(start)?)),
            },
            Some(Keyword::Truncate) => Ok(Statement::Truncate(self.parse_truncate(start)?)),
            Some(Keyword::Lock) => Ok(Statement::Lock(self.parse_lock(start)?)),
            Some(
                Keyword::Begin
                | Keyword::Commit
                | Keyword::End
                | Keyword::Rollback
                | Keyword::Savepoint
                | Keyword::Release,
            ) => Ok(Statement::Transaction(self.parse_transaction()?)),
            Some(Keyword::Set) => Ok(Statement::Set(self.parse_set()?)),
            Some(Keyword::Reset) => Ok(Statement::Set(self.parse_reset()?)),
            Some(Keyword::Show) => Ok(Statement::Show(self.parse_show()?)),
            Some(Keyword::Explain) => Ok(Statement::Explain(self.parse_explain()?)),
            Some(Keyword::Copy) => Ok(Statement::Copy(self.parse_copy()?)),
            Some(Keyword::Prepare) if self.word_eq_at(1, "transaction") => Ok(
                Statement::PrepareTransaction(self.parse_prepare_transaction()?),
            ),
            Some(Keyword::Prepare) => Ok(Statement::Prepare(self.parse_prepare()?)),
            Some(Keyword::Execute) => Ok(Statement::Execute(self.parse_execute()?)),
            Some(Keyword::Deallocate) => Ok(Statement::Deallocate(self.parse_deallocate()?)),
            Some(Keyword::Discard) => Ok(Statement::Discard(self.parse_discard()?)),
            Some(Keyword::Listen) => Ok(Statement::Listen(self.parse_listen()?)),
            Some(Keyword::Unlisten) => Ok(Statement::Unlisten(self.parse_unlisten()?)),
            Some(Keyword::Notify) => Ok(Statement::Notify(self.parse_notify()?)),
            Some(Keyword::Vacuum) => Ok(Statement::Vacuum(self.parse_vacuum()?)),
            Some(Keyword::Analyze) => Ok(Statement::Analyze(self.parse_analyze()?)),
            Some(Keyword::Reindex) => Ok(Statement::Reindex(self.parse_reindex()?)),
            Some(Keyword::Comment) => Ok(Statement::Comment(self.parse_comment()?)),
            Some(Keyword::Do) => Ok(Statement::Do(self.parse_do()?)),
            Some(Keyword::With) => self.parse_with_statement(),
            Some(Keyword::Values) => Ok(Statement::Select(self.parse_select_stmt()?)),
            None if self.check_punct(Punct::LeftParen) => {
                Ok(Statement::Select(self.parse_select_stmt()?))
            }
            _ => Err(self.syntax_error()),
        }
    }

    // -- SELECT ------------------------------------------------------------

    fn parse_select_stmt(&mut self) -> Result<SelectStmt, ParseError> {
        let with = if self.check_keyword(Keyword::With) {
            Some(self.parse_with_clause()?)
        } else {
            None
        };
        self.parse_select_stmt_with(with)
    }

    fn parse_select_stmt_with(
        &mut self,
        with: Option<WithClause>,
    ) -> Result<SelectStmt, ParseError> {
        let start = with
            .as_ref()
            .map_or_else(|| self.peek().span.start, |clause| clause.span.start);
        let body = self.parse_select_body(0)?;
        let mut order_by = Vec::new();
        if self.eat_keyword(Keyword::Order) {
            self.expect_keyword(Keyword::By)?;
            order_by = self.parse_order_by_list()?;
        }
        let locking_before_limit = self.check_keyword(Keyword::For);
        let mut locking = Vec::new();
        if locking_before_limit {
            while self.check_keyword(Keyword::For) {
                locking.push(self.parse_locking_clause()?);
            }
        }
        let mut limit = None;
        let mut offset = None;
        let mut fetch = None;
        let mut has_limit = false;
        let mut has_offset = false;
        loop {
            if !has_limit && self.eat_keyword(Keyword::Limit) {
                has_limit = true;
                if self.eat_keyword(Keyword::All) {
                    limit = None;
                } else {
                    limit = Some(self.parse_expr()?);
                }
            } else if !has_offset && self.eat_keyword(Keyword::Offset) {
                has_offset = true;
                offset = Some(self.parse_expr()?);
                let _ = self.eat_keyword(Keyword::Row) || self.eat_keyword(Keyword::Rows);
            } else if !has_limit && self.check_keyword(Keyword::Fetch) {
                has_limit = true;
                let fetch_start = self.peek().span.start;
                self.bump();
                fetch = Some(Box::new(self.parse_fetch_clause(fetch_start)?));
            } else {
                break;
            }
        }
        if !locking_before_limit {
            while self.check_keyword(Keyword::For) {
                locking.push(self.parse_locking_clause()?);
            }
        }
        Ok(SelectStmt {
            with,
            body,
            order_by,
            limit,
            offset,
            fetch,
            locking,
            span: self.span_from(start),
        })
    }

    fn parse_fetch_clause(&mut self, start: usize) -> Result<FetchClause, ParseError> {
        let _ = self.eat_keyword(Keyword::First) || self.eat_keyword(Keyword::Next);
        let count = if self.check_keyword(Keyword::Row) || self.check_keyword(Keyword::Rows) {
            None
        } else {
            Some(self.parse_expr()?)
        };
        let percent = self.eat_keyword(Keyword::Percent);
        if !self.eat_keyword(Keyword::Row) {
            self.expect_keyword(Keyword::Rows)?;
        }
        let with_ties = if self.eat_keyword(Keyword::Only) {
            false
        } else {
            self.expect_keyword(Keyword::With)?;
            self.expect_keyword(Keyword::Ties)?;
            true
        };
        Ok(FetchClause {
            count,
            with_ties,
            percent,
            span: Span::new(start, self.prev_end),
        })
    }

    fn parse_locking_clause(&mut self) -> Result<LockingClause, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::For)?;
        let strength = if self.eat_keyword(Keyword::Update) {
            LockStrength::Update
        } else if self.eat_keyword(Keyword::Share) {
            LockStrength::Share
        } else if self.eat_keyword(Keyword::No) {
            self.expect_keyword(Keyword::Key)?;
            self.expect_keyword(Keyword::Update)?;
            LockStrength::NoKeyUpdate
        } else if self.eat_keyword(Keyword::Key) {
            self.expect_keyword(Keyword::Share)?;
            LockStrength::KeyShare
        } else {
            return Err(self.syntax_error());
        };
        let mut of = Vec::new();
        if self.eat_keyword(Keyword::Of) {
            of.push(self.parse_object_name()?);
            while self.eat_punct(Punct::Comma) {
                of.push(self.parse_object_name()?);
            }
        }
        let wait = if self.eat_keyword(Keyword::Nowait) {
            LockWait::NoWait
        } else if self.eat_keyword(Keyword::Skip) {
            self.expect_keyword(Keyword::Locked)?;
            LockWait::SkipLocked
        } else {
            LockWait::Default
        };
        Ok(LockingClause {
            strength,
            of,
            wait,
            span: self.span_from(start),
        })
    }

    fn parse_with_clause(&mut self) -> Result<WithClause, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::With)?;
        let recursive = self.eat_keyword(Keyword::Recursive);
        let mut ctes = Vec::new();
        loop {
            let cte_start = self.peek().span.start;
            let name = self.parse_word_ident()?;
            let mut columns = Vec::new();
            if self.eat_punct(Punct::LeftParen) {
                columns = self.parse_ident_list()?;
                self.expect_punct(Punct::RightParen)?;
            }
            self.expect_keyword(Keyword::As)?;
            let materialized = if self.eat_keyword(Keyword::Materialized) {
                Some(true)
            } else if self.eat_keyword(Keyword::Not) {
                self.expect_keyword(Keyword::Materialized)?;
                Some(false)
            } else {
                None
            };
            self.expect_punct(Punct::LeftParen)?;
            let query = Box::new(self.parse_statement()?);
            self.expect_punct(Punct::RightParen)?;
            ctes.push(CommonTableExpr {
                name,
                columns,
                materialized,
                query,
                span: self.span_from(cte_start),
            });
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        Ok(WithClause {
            recursive,
            ctes,
            span: self.span_from(start),
        })
    }

    fn parse_with_statement(&mut self) -> Result<Statement, ParseError> {
        let with = self.parse_with_clause()?;
        let with_span = with.span;
        match self.peek_keyword() {
            Some(Keyword::Select | Keyword::Values | Keyword::Table) => {
                Ok(Statement::Select(self.parse_select_stmt_with(Some(with))?))
            }
            Some(Keyword::Insert) => {
                let mut insert = self.parse_insert()?;
                insert.span = with_span.merge(insert.span);
                insert.with = Some(with);
                Ok(Statement::Insert(insert))
            }
            Some(Keyword::Update) => {
                let mut update = self.parse_update()?;
                update.span = with_span.merge(update.span);
                update.with = Some(with);
                Ok(Statement::Update(update))
            }
            Some(Keyword::Delete) => {
                let mut delete = self.parse_delete()?;
                delete.span = with_span.merge(delete.span);
                delete.with = Some(with);
                Ok(Statement::Delete(delete))
            }
            Some(Keyword::Merge) => {
                let mut merge = self.parse_merge()?;
                merge.span = with_span.merge(merge.span);
                merge.with = Some(with);
                Ok(Statement::Merge(merge))
            }
            None if self.check_punct(Punct::LeftParen) => {
                Ok(Statement::Select(self.parse_select_stmt_with(Some(with))?))
            }
            _ => Err(self.syntax_error()),
        }
    }

    fn parse_select_body(&mut self, min_precedence: u8) -> Result<SelectBody, ParseError> {
        let mut left = self.parse_select_primary()?;
        loop {
            let (op, precedence) = match self.peek_keyword() {
                Some(Keyword::Union) => (SetOperator::Union, 1),
                Some(Keyword::Except) => (SetOperator::Except, 1),
                Some(Keyword::Intersect) => (SetOperator::Intersect, 2),
                _ => break,
            };
            if precedence < min_precedence {
                break;
            }
            let start = left.span().start;
            self.bump();
            let all = self.eat_keyword(Keyword::All);
            let right = self.parse_select_body(precedence + 1)?;
            left = SelectBody::SetOp(Box::new(SetOperation {
                op,
                all,
                left,
                right,
                span: self.span_from(start),
            }));
        }
        Ok(left)
    }

    fn parse_select_primary(&mut self) -> Result<SelectBody, ParseError> {
        if self.eat_punct(Punct::LeftParen) {
            let inner = self.parse_select_stmt()?;
            self.expect_punct(Punct::RightParen)?;
            return Ok(SelectBody::Nested(Box::new(inner)));
        }
        if self.check_keyword(Keyword::Table) {
            let start = self.peek().span.start;
            self.bump();
            let name = self.parse_object_name()?;
            let table_span = self.span_from(start);
            return Ok(SelectBody::Simple(Box::new(SimpleSelect {
                distinct: None,
                targets: vec![SelectItem {
                    kind: SelectItemKind::Wildcard { qualifier: None },
                    alias: None,
                    span: table_span,
                }],
                into: None,
                from: vec![FromItem {
                    relation: FromRelation::Table {
                        name,
                        alias: None,
                        only: false,
                    },
                    joins: Vec::new(),
                    span: table_span,
                }],
                selection: None,
                group_by: Vec::new(),
                having: None,
                window: Vec::new(),
                span: table_span,
            })));
        }
        if self.check_keyword(Keyword::Values) {
            let start = self.peek().span.start;
            self.bump();
            let mut rows = Vec::new();
            loop {
                self.expect_punct(Punct::LeftParen)?;
                let row = if self.check_punct(Punct::RightParen) {
                    Vec::new()
                } else {
                    self.parse_expr_list()?
                };
                self.expect_punct(Punct::RightParen)?;
                rows.push(row);
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            return Ok(SelectBody::Values {
                rows,
                span: self.span_from(start),
            });
        }
        Ok(SelectBody::Simple(Box::new(self.parse_simple_select()?)))
    }

    fn parse_simple_select(&mut self) -> Result<SimpleSelect, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Select)?;
        let _ = self.eat_keyword(Keyword::All);
        let mut distinct = None;
        if self.check_keyword(Keyword::Distinct) {
            let dstart = self.peek().span.start;
            self.bump();
            let mut on = None;
            if self.eat_keyword(Keyword::On) {
                self.expect_punct(Punct::LeftParen)?;
                on = Some(self.parse_expr_list()?);
                self.expect_punct(Punct::RightParen)?;
            }
            distinct = Some(Distinct {
                on,
                span: self.span_from(dstart),
            });
        }
        let targets = if self.check_keyword(Keyword::Into) || self.check_keyword(Keyword::From) {
            Vec::new()
        } else {
            self.parse_select_items()?
        };
        let into = if self.check_keyword(Keyword::Into) {
            let into_start = self.peek().span.start;
            self.bump();
            let temporary = self.eat_keyword(Keyword::Temp) || self.eat_keyword(Keyword::Temporary);
            let _ = self.eat_keyword(Keyword::Table);
            let table = self.parse_word_object_name()?;
            Some(IntoClause {
                temporary,
                table,
                span: Span::new(into_start, self.prev_end),
            })
        } else {
            None
        };
        let mut from = Vec::new();
        if self.eat_keyword(Keyword::From) {
            from = self.parse_from_list()?;
        }
        let selection = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let mut group_by = Vec::new();
        if self.eat_keyword(Keyword::Group) {
            self.expect_keyword(Keyword::By)?;
            let _ = self.eat_keyword(Keyword::All) || self.eat_keyword(Keyword::Distinct);
            group_by = self.parse_group_by_list()?;
        }
        let having = if self.eat_keyword(Keyword::Having) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let mut window = Vec::new();
        if self.eat_keyword(Keyword::Window) {
            loop {
                let window_start = self.peek().span.start;
                let name = self.parse_ident()?;
                self.expect_keyword(Keyword::As)?;
                self.expect_punct(Punct::LeftParen)?;
                let spec = self.parse_window_spec()?;
                self.expect_punct(Punct::RightParen)?;
                window.push(NamedWindow {
                    name,
                    spec,
                    span: self.span_from(window_start),
                });
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        }
        Ok(SimpleSelect {
            distinct,
            targets,
            into,
            from,
            selection,
            group_by,
            having,
            window,
            span: self.span_from(start),
        })
    }

    fn parse_group_by_list(&mut self) -> Result<Vec<GroupByItem>, ParseError> {
        let mut items = vec![self.parse_group_by_item()?];
        while self.eat_punct(Punct::Comma) {
            items.push(self.parse_group_by_item()?);
        }
        Ok(items)
    }

    fn parse_group_by_item(&mut self) -> Result<GroupByItem, ParseError> {
        let start = self.peek().span.start;
        let kind = if self.eat_keyword(Keyword::Grouping) {
            self.expect_keyword(Keyword::Sets)?;
            GroupByItemKind::GroupingSets(self.parse_grouping_element_list()?)
        } else if self.eat_keyword(Keyword::Rollup) {
            GroupByItemKind::Rollup(self.parse_grouping_element_list()?)
        } else if self.eat_keyword(Keyword::Cube) {
            GroupByItemKind::Cube(self.parse_grouping_element_list()?)
        } else if self.check_punct(Punct::LeftParen)
            && matches!(self.token_at(1).kind, TokenKind::Punct(Punct::RightParen))
        {
            self.bump();
            self.bump();
            GroupByItemKind::Empty
        } else {
            GroupByItemKind::Expr(self.parse_expr()?)
        };
        Ok(GroupByItem {
            kind,
            span: self.span_from(start),
        })
    }

    fn parse_grouping_element_list(&mut self) -> Result<Vec<GroupByItem>, ParseError> {
        self.expect_punct(Punct::LeftParen)?;
        let mut items = Vec::new();
        if !self.check_punct(Punct::RightParen) {
            loop {
                items.push(self.parse_group_by_item()?);
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        }
        self.expect_punct(Punct::RightParen)?;
        Ok(items)
    }

    fn parse_select_items(&mut self) -> Result<Vec<SelectItem>, ParseError> {
        let mut items = Vec::new();
        loop {
            let start = self.peek().span.start;
            match self.parse_select_item() {
                Ok(item) => items.push(item),
                Err(error) => {
                    if !self.recovering {
                        return Err(error);
                    }
                    self.record_error(error);
                    let span = self.span_from(start);
                    items.push(SelectItem {
                        kind: SelectItemKind::Expr(Expr {
                            kind: ExprKind::Error,
                            span,
                        }),
                        alias: None,
                        span,
                    });
                    self.synchronize_select_item();
                }
            }
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        Ok(items)
    }

    fn parse_select_item(&mut self) -> Result<SelectItem, ParseError> {
        let start = self.peek().span.start;
        if self.check_operator("*") {
            let token = self.advance();
            return Ok(SelectItem {
                kind: SelectItemKind::Wildcard { qualifier: None },
                alias: None,
                span: token.span,
            });
        }
        if let Some((qualifier, span)) = self.try_parse_qualified_wildcard()? {
            return Ok(SelectItem {
                kind: SelectItemKind::Wildcard {
                    qualifier: Some(qualifier),
                },
                alias: None,
                span,
            });
        }
        let expr = self.parse_expr()?;
        let alias = self.parse_optional_alias()?;
        Ok(SelectItem {
            kind: SelectItemKind::Expr(expr),
            alias,
            span: self.span_from(start),
        })
    }

    fn try_parse_qualified_wildcard(&mut self) -> Result<Option<(ObjectName, Span)>, ParseError> {
        let start = self.peek().span.start;
        if !self.is_ident_like(0)
            && !matches!(self.peek().kind, TokenKind::Keyword(keyword) if keyword_can_be_name(keyword))
        {
            return Ok(None);
        }
        let mut offset = 1;
        loop {
            if !matches!(self.token_at(offset).kind, TokenKind::Punct(Punct::Dot)) {
                return Ok(None);
            }
            if matches!(&self.token_at(offset + 1).kind, TokenKind::Operator(op) if op == "*") {
                break;
            }
            if self.is_word_like(offset + 1) {
                offset += 2;
            } else {
                return Ok(None);
            }
        }
        let mut parts = vec![self.parse_name_ident()?];
        while self.check_punct(Punct::Dot) && self.is_word_like(1) {
            self.bump();
            parts.push(self.parse_word_ident()?);
        }
        self.expect_punct(Punct::Dot)?;
        let star = self.advance();
        let name_span = Span::new(start, star.span.start);
        Ok(Some((
            ObjectName {
                parts,
                span: name_span,
            },
            Span::new(start, star.span.end),
        )))
    }

    fn parse_optional_alias(&mut self) -> Result<Option<Ident>, ParseError> {
        if self.eat_keyword(Keyword::As) {
            return Ok(Some(self.parse_alias_ident()?));
        }
        if self.is_ident_like(0) {
            // `ABSENT ON NULL` after a JSON_ARRAY subquery belongs to the
            // JSON constructor, not to the subquery's select list.
            if self.word_eq_at(0, "absent")
                && self.word_eq_at(1, "on")
            {
                return Ok(None);
            }
            return Ok(Some(self.parse_ident()?));
        }
        Ok(None)
    }

    /// Parses the identifier after an explicit `AS`; column labels may be
    /// non-reserved keywords such as `first` or `true`.
    fn parse_alias_ident(&mut self) -> Result<Ident, ParseError> {
        match self.peek().kind {
            TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => self.parse_ident(),
            TokenKind::Keyword(_) => self.parse_word_ident(),
            _ => Err(self.syntax_error()),
        }
    }

    fn parse_order_by_list(&mut self) -> Result<Vec<OrderByItem>, ParseError> {
        let mut items = Vec::new();
        loop {
            let start = self.peek().span.start;
            let expr = self.parse_expr()?;
            let using = if self.eat_keyword(Keyword::Using) {
                Some(self.parse_sort_operator()?)
            } else {
                None
            };
            let order = if using.is_none() {
                self.parse_sort_order()
            } else {
                None
            };
            let nulls = self.parse_nulls_order()?;
            items.push(OrderByItem {
                expr,
                order,
                nulls,
                using,
                span: self.span_from(start),
            });
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        Ok(items)
    }

    // -- FROM --------------------------------------------------------------

    fn parse_from_list(&mut self) -> Result<Vec<FromItem>, ParseError> {
        let mut items = vec![self.parse_from_item()?];
        while self.eat_punct(Punct::Comma) {
            items.push(self.parse_from_item()?);
        }
        Ok(items)
    }

    fn parse_from_item(&mut self) -> Result<FromItem, ParseError> {
        let start = self.peek().span.start;
        let relation = self.parse_from_relation()?;
        let mut joins = Vec::new();
        loop {
            let join_start = self.peek().span.start;
            let natural = self.eat_keyword(Keyword::Natural);
            let kind = if self.eat_keyword(Keyword::Join) {
                JoinKind::Inner
            } else if self.eat_keyword(Keyword::Inner) {
                self.expect_keyword(Keyword::Join)?;
                JoinKind::Inner
            } else if self.eat_keyword(Keyword::Left) {
                let _ = self.eat_keyword(Keyword::Outer);
                self.expect_keyword(Keyword::Join)?;
                JoinKind::Left
            } else if self.eat_keyword(Keyword::Right) {
                let _ = self.eat_keyword(Keyword::Outer);
                self.expect_keyword(Keyword::Join)?;
                JoinKind::Right
            } else if self.eat_keyword(Keyword::Full) {
                let _ = self.eat_keyword(Keyword::Outer);
                self.expect_keyword(Keyword::Join)?;
                JoinKind::Full
            } else if self.eat_keyword(Keyword::Cross) {
                self.expect_keyword(Keyword::Join)?;
                JoinKind::Cross
            } else if natural {
                return Err(self.syntax_error());
            } else {
                break;
            };
            let joined = self.parse_from_relation()?;
            let constraint = if natural {
                JoinConstraint::None
            } else if self.eat_keyword(Keyword::On) {
                JoinConstraint::On(self.parse_expr()?)
            } else if self.eat_keyword(Keyword::Using) {
                self.expect_punct(Punct::LeftParen)?;
                let columns = self.parse_ident_list()?;
                self.expect_punct(Punct::RightParen)?;
                JoinConstraint::Using(columns)
            } else {
                JoinConstraint::None
            };
            if self.check_keyword(Keyword::As) {
                let _ = self.parse_optional_table_alias()?;
            }
            joins.push(Join {
                kind,
                natural,
                relation: joined,
                constraint,
                span: self.span_from(join_start),
            });
        }
        Ok(FromItem {
            relation,
            joins,
            span: self.span_from(start),
        })
    }

    fn parse_from_relation(&mut self) -> Result<FromRelation, ParseError> {
        let lateral = self.eat_keyword(Keyword::Lateral);
        if self.check_word("rows") && self.word_eq_at(1, "from") {
            self.bump();
            self.bump();
            self.expect_punct(Punct::LeftParen)?;
            let mut functions = Vec::new();
            if !self.check_punct(Punct::RightParen) {
                loop {
                    functions.push(self.parse_expr()?);
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightParen)?;
            let with_ordinality = if self.eat_keyword(Keyword::With) {
                self.expect_word("ordinality")?;
                true
            } else {
                false
            };
            let alias = self.parse_optional_table_alias()?;
            return Ok(FromRelation::RowsFrom {
                functions,
                with_ordinality,
                lateral,
                alias,
            });
        }
        if self.eat_punct(Punct::LeftParen) {
            if self.looks_like_select() {
                let saved_index = self.index;
                let saved_prev_end = self.prev_end;
                if let Ok(query) = self.parse_select_stmt() {
                    if self.eat_punct(Punct::RightParen) {
                        let alias = self.parse_optional_table_alias()?;
                        return Ok(FromRelation::Subquery {
                            query: Box::new(query),
                            lateral,
                            alias,
                        });
                    }
                }
                self.index = saved_index;
                self.prev_end = saved_prev_end;
            }
            let item = self.parse_from_item()?;
            self.expect_punct(Punct::RightParen)?;
            let alias = self.parse_optional_table_alias()?;
            return Ok(FromRelation::Join {
                item: Box::new(item),
                alias,
            });
        }
        let start = self.peek().span.start;
        let only = self.eat_keyword(Keyword::Only);
        let name = self.parse_relation_name()?;
        let _ = self.eat_operator("*");
        let mut relation = if self.check_punct(Punct::LeftParen) {
            let call = self.parse_function_call(name, start)?;
            let with_ordinality = if self.eat_keyword(Keyword::With) {
                self.expect_word("ordinality")?;
                true
            } else {
                false
            };
            FromRelation::Function {
                call,
                with_ordinality,
                lateral,
                alias: None,
            }
        } else {
            if lateral {
                return Err(self.syntax_error());
            }
            FromRelation::Table {
                name,
                alias: None,
                only,
            }
        };
        let pre_alias = if self.check_word("tablesample") {
            None
        } else {
            self.parse_optional_table_alias()?
        };
        if self.eat_word("tablesample") {
            let method = self.parse_word_ident()?;
            self.expect_punct(Punct::LeftParen)?;
            let percent = self.parse_expr()?;
            self.expect_punct(Punct::RightParen)?;
            let repeatable = if self.eat_keyword(Keyword::Repeatable) {
                self.expect_punct(Punct::LeftParen)?;
                let value = self.parse_expr()?;
                self.expect_punct(Punct::RightParen)?;
                Some(Box::new(value))
            } else {
                None
            };
            let post_alias = self.parse_optional_table_alias()?;
            relation = FromRelation::TableSample {
                relation: Box::new(relation),
                method,
                percent: Box::new(percent),
                repeatable,
                alias: post_alias.or(pre_alias),
            };
        } else {
            relation = match relation {
                FromRelation::Table { name, only, .. } => FromRelation::Table {
                    name,
                    alias: pre_alias,
                    only,
                },
                FromRelation::Function {
                    call,
                    with_ordinality,
                    lateral: l,
                    ..
                } => FromRelation::Function {
                    call,
                    with_ordinality,
                    lateral: l,
                    alias: pre_alias,
                },
                other => other,
            };
        }
        Ok(relation)
    }

    fn parse_relation_name(&mut self) -> Result<ObjectName, ParseError> {
        self.parse_object_name()
    }

    fn parse_optional_table_alias(&mut self) -> Result<Option<Alias>, ParseError> {
        let has_as = self.eat_keyword(Keyword::As);
        if !has_as && !self.is_ident_like(0) {
            return Ok(None);
        }
        let start = self.peek().span.start;
        let name = if self.check_punct(Punct::LeftParen) {
            Ident {
                value: String::new(),
                quoted: false,
                span: Span::empty(start),
            }
        } else {
            self.parse_ident()?
        };
        let (columns, column_types) = if self.eat_punct(Punct::LeftParen) {
            let mut columns = Vec::new();
            let mut column_types = Vec::new();
            if !self.check_punct(Punct::RightParen) {
                loop {
                    columns.push(self.parse_name_ident()?);
                    // A table-function alias may declare column types, as in
                    // `AS t(a int, b text)`.
                    let column_type =
                        if !self.check_punct(Punct::Comma) && !self.check_punct(Punct::RightParen)
                        {
                            Some(self.parse_type_name()?)
                        } else {
                            None
                        };
                    column_types.push(column_type);
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightParen)?;
            (columns, column_types)
        } else {
            (Vec::new(), Vec::new())
        };
        Ok(Some(Alias {
            name,
            columns,
            column_types,
            span: self.span_from(start),
        }))
    }

    // -- expressions -------------------------------------------------------

    fn parse_expr(&mut self) -> Result<Expr, ParseError> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_and()?;
        while self.eat_keyword(Keyword::Or) {
            let start = expr.span.start;
            let right = self.parse_and()?;
            expr = Self::binary(BinaryOp::Or, expr, right, self.span_from(start));
        }
        Ok(expr)
    }

    fn parse_and(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_not()?;
        while self.eat_keyword(Keyword::And) {
            let start = expr.span.start;
            let right = self.parse_not()?;
            expr = Self::binary(BinaryOp::And, expr, right, self.span_from(start));
        }
        Ok(expr)
    }

    fn parse_not(&mut self) -> Result<Expr, ParseError> {
        if self.check_keyword(Keyword::Not) {
            let start = self.peek().span.start;
            self.bump();
            let operand = self.parse_not()?;
            return Ok(Expr {
                kind: ExprKind::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(operand),
                },
                span: self.span_from(start),
            });
        }
        self.parse_is()
    }

    fn parse_is(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_comparison()?;
        loop {
            let start = expr.span.start;
            if self.eat_keyword(Keyword::Is) {
                let negated = self.eat_keyword(Keyword::Not);
                if self.eat_keyword(Keyword::Null) {
                    expr = Expr {
                        kind: ExprKind::IsNull {
                            expr: Box::new(expr),
                            negated,
                        },
                        span: self.span_from(start),
                    };
                } else if self.eat_keyword(Keyword::True) {
                    expr = Self::is_bool(expr, Some(true), negated, self.span_from(start));
                } else if self.eat_keyword(Keyword::False) {
                    expr = Self::is_bool(expr, Some(false), negated, self.span_from(start));
                } else if self.eat_keyword(Keyword::Unknown) {
                    expr = Self::is_bool(expr, None, negated, self.span_from(start));
                } else if self.eat_keyword(Keyword::Distinct) {
                    self.expect_keyword(Keyword::From)?;
                    let right = self.parse_comparison()?;
                    expr = Expr {
                        kind: ExprKind::IsDistinctFrom {
                            left: Box::new(expr),
                            right: Box::new(right),
                            negated,
                        },
                        span: self.span_from(start),
                    };
                } else if self.eat_word("json") {
                    let item_type = if self.eat_word("value") {
                        Some(crate::ast::JsonItemType::Value)
                    } else if self.eat_word("array") {
                        Some(crate::ast::JsonItemType::Array)
                    } else if self.eat_word("object") {
                        Some(crate::ast::JsonItemType::Object)
                    } else if self.eat_word("scalar") {
                        Some(crate::ast::JsonItemType::Scalar)
                    } else {
                        None
                    };
                    let unique_keys = if self.eat_word("with") {
                        self.expect_word("unique")?;
                        let _ = self.eat_word("keys");
                        true
                    } else if self.eat_word("without") {
                        self.expect_word("unique")?;
                        let _ = self.eat_word("keys");
                        false
                    } else {
                        false
                    };
                    expr = Expr {
                        kind: ExprKind::IsJson {
                            expr: Box::new(expr),
                            negated,
                            item_type,
                            unique_keys,
                        },
                        span: self.span_from(start),
                    };
                } else if let Some(form) = self.parse_normalization_form() {
                    let mut args = vec![expr];
                    if let Some(form) = form {
                        let span = form.span;
                        args.push(Expr {
                            kind: ExprKind::Literal(crate::ast::Literal::String(form.value)),
                            span,
                        });
                    }
                    let call = Self::system_function("is_normalized", args, self.span_from(start));
                    expr = if negated {
                        Expr {
                            kind: ExprKind::Unary {
                                op: UnaryOp::Not,
                                expr: Box::new(call),
                            },
                            span: self.span_from(start),
                        }
                    } else {
                        call
                    };
                } else {
                    return Err(self.syntax_error());
                }
            } else if self.eat_keyword(Keyword::IsNull) {
                expr = Expr {
                    kind: ExprKind::IsNull {
                        expr: Box::new(expr),
                        negated: false,
                    },
                    span: self.span_from(start),
                };
            } else if self.eat_keyword(Keyword::NotNull) {
                expr = Expr {
                    kind: ExprKind::IsNull {
                        expr: Box::new(expr),
                        negated: true,
                    },
                    span: self.span_from(start),
                };
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn is_bool(expr: Expr, value: Option<bool>, negated: bool, span: Span) -> Expr {
        Expr {
            kind: ExprKind::IsBool {
                expr: Box::new(expr),
                value,
                negated,
            },
            span,
        }
    }

    /// Parses the optional normalization form and the trailing `NORMALIZED`
    /// keyword of `expr IS [NOT] [NFC|NFD|NFKC|NFKD] NORMALIZED`.
    fn parse_normalization_form(&mut self) -> Option<Option<Ident>> {
        if self.check_word("normalized") {
            self.bump();
            return Some(None);
        }
        let word = self.peek_word()?;
        if !matches!(word.as_str(), "nfc" | "nfd" | "nfkc" | "nfkd") {
            return None;
        }
        if !matches!(self.word_at(1).as_deref(), Some("normalized")) {
            return None;
        }
        let form = self.parse_word_ident().ok()?;
        self.bump();
        Some(Some(form))
    }

    /// Builds a call to a schema-less system function.
    fn system_function(name: &str, args: Vec<Expr>, span: Span) -> Expr {
        Expr {
            kind: ExprKind::Function(FunctionCall {
                name: ObjectName {
                    parts: vec![Ident {
                        value: name.to_owned(),
                        quoted: false,
                        span,
                    }],
                    span,
                },
                args: args.into_iter().map(FunctionArg::Expr).collect(),
                distinct: false,
                star: false,
                variadic: false,
                order_by: Vec::new(),
                within_group: Vec::new(),
                filter: None,
                over: None,
                span,
            }),
            span,
        }
    }

    fn catalog_function(name: &str, args: Vec<Expr>, span: Span) -> Expr {
        let mut expr = Self::system_function(name, args, span);
        if let ExprKind::Function(call) = &mut expr.kind {
            Self::qualify_catalog(&mut call.name);
        }
        expr
    }

    fn qualify_catalog(name: &mut ObjectName) {
        name.parts.insert(
            0,
            Ident {
                value: "pg_catalog".to_owned(),
                quoted: false,
                span: name.span,
            },
        );
    }

    fn parse_comparison(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_like_level()?;
        // Plain comparisons are non-associative; quantified operators have higher precedence.
        let mut plain_comparison = false;
        loop {
            if self.check_word("overlaps") {
                let start = expr.span.start;
                self.bump();
                let right = self.parse_like_level()?;
                let (ExprKind::Row(mut left_items), ExprKind::Row(right_items)) =
                    (expr.kind, right.kind)
                else {
                    return Err(ParseError::new(
                        "OVERLAPS requires two row values",
                        start,
                        "overlaps",
                    ));
                };
                if left_items.len() != 2 || right_items.len() != 2 {
                    return Err(ParseError::new(
                        "OVERLAPS requires rows with two fields",
                        start,
                        "overlaps",
                    ));
                }
                left_items.extend(right_items);
                expr = Self::catalog_function("overlaps", left_items, self.span_from(start));
                continue;
            }
            let op = match self.peek_operator().as_deref() {
                Some("=") => BinaryOp::Eq,
                Some("<>" | "!=") => BinaryOp::NotEq,
                Some("<") => BinaryOp::Lt,
                Some("<=") => BinaryOp::LtEq,
                Some(">") => BinaryOp::Gt,
                Some(">=") => BinaryOp::GtEq,
                _ => break,
            };
            if plain_comparison {
                return Err(self.syntax_error());
            }
            let start = expr.span.start;
            self.bump();
            if let Some(quantifier) = self.parse_quantifier() {
                let right = self.parse_any_all_right()?;
                expr = Expr {
                    kind: ExprKind::AnyAll(AnyAllExpr {
                        left: Box::new(expr),
                        op,
                        quantifier,
                        right,
                    }),
                    span: self.span_from(start),
                };
            } else {
                let right = self.parse_like_level()?;
                expr = Self::binary(op, expr, right, self.span_from(start));
                plain_comparison = true;
            }
        }
        Ok(expr)
    }

    fn parse_quantifier(&mut self) -> Option<Quantifier> {
        let quantifier = match self.peek_keyword() {
            Some(Keyword::Any) => Quantifier::Any,
            Some(Keyword::All) => Quantifier::All,
            Some(Keyword::Some) => Quantifier::Some,
            _ => return None,
        };
        self.bump();
        Some(quantifier)
    }

    fn parse_any_all_right(&mut self) -> Result<AnyAllRight, ParseError> {
        self.expect_punct(Punct::LeftParen)?;
        let right = if self.looks_like_select() {
            AnyAllRight::Subquery(Box::new(self.parse_select_stmt()?))
        } else {
            AnyAllRight::Array(Box::new(self.parse_expr()?))
        };
        self.expect_punct(Punct::RightParen)?;
        Ok(right)
    }

    fn parse_like_level(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_other_operator()?;
        loop {
            let start = expr.span.start;
            let negated = if self.check_keyword(Keyword::Not)
                && matches!(
                    self.token_at(1).kind,
                    TokenKind::Keyword(
                        Keyword::Between
                            | Keyword::In
                            | Keyword::Like
                            | Keyword::Ilike
                            | Keyword::Similar
                    )
                ) {
                self.bump();
                true
            } else {
                false
            };
            if self.eat_keyword(Keyword::Between) {
                let symmetric = if self.eat_keyword(Keyword::Symmetric) {
                    true
                } else {
                    let _ = self.eat_keyword(Keyword::Asymmetric);
                    false
                };
                let low = self.parse_other_operator()?;
                self.expect_keyword(Keyword::And)?;
                let high = self.parse_other_operator()?;
                expr = Expr {
                    kind: ExprKind::Between {
                        expr: Box::new(expr),
                        low: Box::new(low),
                        high: Box::new(high),
                        negated,
                        symmetric,
                    },
                    span: self.span_from(start),
                };
            } else if self.eat_keyword(Keyword::In) {
                self.expect_punct(Punct::LeftParen)?;
                if self.looks_like_select() {
                    let subquery = self.parse_select_stmt()?;
                    self.expect_punct(Punct::RightParen)?;
                    expr = Expr {
                        kind: ExprKind::InSubquery {
                            expr: Box::new(expr),
                            subquery: Box::new(subquery),
                            negated,
                        },
                        span: self.span_from(start),
                    };
                } else {
                    let list = self.parse_expr_list()?;
                    self.expect_punct(Punct::RightParen)?;
                    expr = Expr {
                        kind: ExprKind::InList {
                            expr: Box::new(expr),
                            list,
                            negated,
                        },
                        span: self.span_from(start),
                    };
                }
            } else if let Some((similar, case_insensitive)) = if self.eat_keyword(Keyword::Like) {
                Some((false, false))
            } else if self.eat_keyword(Keyword::Ilike) {
                Some((false, true))
            } else if self.eat_keyword(Keyword::Similar) {
                self.expect_keyword(Keyword::To)?;
                Some((true, false))
            } else {
                None
            } {
                if let Some(quantifier) = self.parse_quantifier() {
                    let right = self.parse_any_all_right()?;
                    let op = match (similar, case_insensitive, negated) {
                        (true, _, false) => BinaryOp::SimilarTo,
                        (true, _, true) => BinaryOp::NotSimilarTo,
                        (false, true, false) => BinaryOp::ILike,
                        (false, true, true) => BinaryOp::NotILike,
                        (false, false, false) => BinaryOp::Like,
                        (false, false, true) => BinaryOp::NotLike,
                    };
                    expr = Expr {
                        kind: ExprKind::AnyAll(AnyAllExpr {
                            left: Box::new(expr),
                            op,
                            quantifier,
                            right,
                        }),
                        span: self.span_from(start),
                    };
                } else {
                    let pattern = self.parse_other_operator()?;
                    let escape = if self.eat_keyword(Keyword::Escape) {
                        Some(Box::new(self.parse_other_operator()?))
                    } else {
                        None
                    };
                    expr = Expr {
                        kind: ExprKind::Like {
                            expr: Box::new(expr),
                            pattern: Box::new(pattern),
                            escape,
                            case_insensitive,
                            similar,
                            negated,
                        },
                        span: self.span_from(start),
                    };
                }
            } else {
                if negated {
                    return Err(self.syntax_error());
                }
                break;
            }
        }
        Ok(expr)
    }

    fn parse_other_operator(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_additive()?;
        while let Some(text) = self.peek_operator() {
            if matches!(
                text.as_str(),
                "+" | "-" | "*" | "/" | "%" | "^" | "=" | "<>" | "!=" | "<" | "<=" | ">" | ">="
            ) {
                break;
            }
            let op = match text.as_str() {
                "~~" => BinaryOp::Like,
                "!~~" => BinaryOp::NotLike,
                "~~*" => BinaryOp::ILike,
                "!~~*" => BinaryOp::NotILike,
                _ => BinaryOp::Other(text),
            };
            let start = expr.span.start;
            self.bump();
            if let Some(quantifier) = self.parse_quantifier() {
                let right = self.parse_any_all_right()?;
                expr = Expr {
                    kind: ExprKind::AnyAll(AnyAllExpr {
                        left: Box::new(expr),
                        op,
                        quantifier,
                        right,
                    }),
                    span: self.span_from(start),
                };
            } else {
                let right = self.parse_additive()?;
                expr = Self::binary(op, expr, right, self.span_from(start));
            }
        }
        Ok(expr)
    }

    fn parse_additive(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_multiplicative()?;
        loop {
            let op = if self.eat_operator("+") {
                BinaryOp::Add
            } else if self.eat_operator("-") {
                BinaryOp::Sub
            } else {
                break;
            };
            let start = expr.span.start;
            if let Some(quantifier) = self.parse_quantifier() {
                let right = self.parse_any_all_right()?;
                expr = Expr {
                    kind: ExprKind::AnyAll(AnyAllExpr {
                        left: Box::new(expr),
                        op,
                        quantifier,
                        right,
                    }),
                    span: self.span_from(start),
                };
            } else {
                let right = self.parse_multiplicative()?;
                expr = Self::binary(op, expr, right, self.span_from(start));
            }
        }
        Ok(expr)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_exponent()?;
        loop {
            let op = if self.eat_operator("*") {
                BinaryOp::Mul
            } else if self.eat_operator("/") {
                BinaryOp::Div
            } else if self.eat_operator("%") {
                BinaryOp::Mod
            } else {
                break;
            };
            let start = expr.span.start;
            if let Some(quantifier) = self.parse_quantifier() {
                let right = self.parse_any_all_right()?;
                expr = Expr {
                    kind: ExprKind::AnyAll(AnyAllExpr {
                        left: Box::new(expr),
                        op,
                        quantifier,
                        right,
                    }),
                    span: self.span_from(start),
                };
            } else {
                let right = self.parse_exponent()?;
                expr = Self::binary(op, expr, right, self.span_from(start));
            }
        }
        Ok(expr)
    }

    fn parse_exponent(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_at_time_zone()?;
        while self.eat_operator("^") {
            let start = expr.span.start;
            let right = self.parse_at_time_zone()?;
            expr = Self::binary(BinaryOp::Exp, expr, right, self.span_from(start));
        }
        Ok(expr)
    }

    fn parse_at_time_zone(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_collation()?;
        while self.check_word("at")
            && matches!(self.word_at(1).as_deref(), Some("time" | "local"))
        {
            let start = expr.span.start;
            self.bump();
            if self.eat_word("local") {
                let zone = Self::catalog_function(
                    "current_setting",
                    vec![Expr {
                        kind: ExprKind::Literal(crate::ast::Literal::String(
                            "TimeZone".to_owned(),
                        )),
                        span: self.span_from(start),
                    }],
                    self.span_from(start),
                );
                expr = Self::catalog_function("timezone", vec![zone, expr], self.span_from(start));
            } else {
                self.expect_word("time")?;
                self.expect_word("zone")?;
                let zone = self.parse_collation()?;
                expr = Self::catalog_function("timezone", vec![zone, expr], self.span_from(start));
            }
        }
        Ok(expr)
    }

    fn parse_collation(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_unary()?;
        while self.eat_keyword(Keyword::Collate) {
            let start = expr.span.start;
            let collation = self.parse_object_name()?;
            expr = Expr {
                kind: ExprKind::Collate {
                    expr: Box::new(expr),
                    collation,
                },
                span: self.span_from(start),
            };
            expr = self.parse_postfix_tail(expr)?;
        }
        Ok(expr)
    }

    fn parse_unary(&mut self) -> Result<Expr, ParseError> {
        let op = if self.check_operator("+") {
            Some(UnaryOp::Plus)
        } else if self.check_operator("-") {
            Some(UnaryOp::Minus)
        } else if let Some(text) = self.peek_operator() {
            Some(UnaryOp::Other(text))
        } else {
            None
        };
        if let Some(op) = op {
            let start = self.peek().span.start;
            self.bump();
            let operand = self.parse_unary()?;
            return Ok(Expr {
                kind: ExprKind::Unary {
                    op,
                    expr: Box::new(operand),
                },
                span: self.span_from(start),
            });
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Result<Expr, ParseError> {
        let expr = self.parse_primary()?;
        self.parse_postfix_tail(expr)
    }

    fn parse_postfix_tail(&mut self, mut expr: Expr) -> Result<Expr, ParseError> {
        loop {
            let start = expr.span.start;
            if self.eat_punct(Punct::DoubleColon) {
                let type_name = self.parse_type_name()?;
                expr = Expr {
                    kind: ExprKind::Cast {
                        expr: Box::new(expr),
                        type_name,
                    },
                    span: self.span_from(start),
                };
            } else if self.eat_punct(Punct::LeftBracket) {
                let lower =
                    if self.check_punct(Punct::RightBracket) || self.check_punct(Punct::Colon) {
                        None
                    } else {
                        Some(Box::new(self.parse_expr()?))
                    };
                let is_slice = self.eat_punct(Punct::Colon);
                let upper = if is_slice {
                    if self.check_punct(Punct::RightBracket) {
                        None
                    } else {
                        Some(Box::new(self.parse_expr()?))
                    }
                } else {
                    None
                };
                self.expect_punct(Punct::RightBracket)?;
                expr = Expr {
                    kind: ExprKind::Subscript {
                        expr: Box::new(expr),
                        lower,
                        upper,
                        is_slice,
                    },
                    span: self.span_from(start),
                };
            } else if self.eat_punct(Punct::Dot) {
                let field = if self.check_operator("*") {
                    let token = self.advance();
                    Ident {
                        value: "*".to_string(),
                        quoted: false,
                        span: token.span,
                    }
                } else {
                    self.parse_word_ident()?
                };
                expr = Expr {
                    kind: ExprKind::FieldAccess {
                        expr: Box::new(expr),
                        field,
                    },
                    span: self.span_from(start),
                };
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, ParseError> {
        let start = self.peek().span.start;
        let token = self.peek().clone();
        match token.kind {
            TokenKind::Punct(Punct::LeftParen) => self.parse_parenthesized_expr(),
            TokenKind::Number(text) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Number(text)),
                    span: token.span,
                })
            }
            TokenKind::String(value) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::String(value)),
                    span: token.span,
                })
            }
            TokenKind::Parameter(index) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Parameter(index),
                    span: token.span,
                })
            }
            TokenKind::BitString(value) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::BitString(value)),
                    span: token.span,
                })
            }
            TokenKind::HexString(value) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::HexString(value)),
                    span: token.span,
                })
            }
            TokenKind::Keyword(Keyword::True) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Boolean(true)),
                    span: token.span,
                })
            }
            TokenKind::Keyword(Keyword::False) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Boolean(false)),
                    span: token.span,
                })
            }
            TokenKind::Keyword(Keyword::Null) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Null),
                    span: token.span,
                })
            }
            TokenKind::Keyword(Keyword::Default) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Default,
                    span: token.span,
                })
            }
            TokenKind::Keyword(Keyword::CurrentDate) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::CurrentDate,
                    span: self.span_from(start),
                })
            }
            TokenKind::Keyword(Keyword::CurrentTime) => {
                self.bump();
                let precision = self.parse_datetime_precision()?;
                Ok(Expr {
                    kind: ExprKind::CurrentTime(precision),
                    span: self.span_from(start),
                })
            }
            TokenKind::Keyword(Keyword::CurrentTimestamp) => {
                self.bump();
                let precision = self.parse_datetime_precision()?;
                Ok(Expr {
                    kind: ExprKind::CurrentTimestamp(precision),
                    span: self.span_from(start),
                })
            }
            TokenKind::Keyword(Keyword::LocalTime) => {
                self.bump();
                let precision = self.parse_datetime_precision()?;
                Ok(Expr {
                    kind: ExprKind::LocalTime(precision),
                    span: self.span_from(start),
                })
            }
            TokenKind::Keyword(Keyword::LocalTimestamp) => {
                self.bump();
                let precision = self.parse_datetime_precision()?;
                Ok(Expr {
                    kind: ExprKind::LocalTimestamp(precision),
                    span: self.span_from(start),
                })
            }
            TokenKind::Keyword(Keyword::Case) => self.parse_case(),
            TokenKind::Keyword(Keyword::Cast) => {
                self.bump();
                self.expect_punct(Punct::LeftParen)?;
                let expr = self.parse_expr()?;
                self.expect_keyword(Keyword::As)?;
                let type_name = self.parse_type_name()?;
                let collation = if self.eat_keyword(Keyword::Collate) {
                    Some(self.parse_object_name()?)
                } else {
                    None
                };
                self.expect_punct(Punct::RightParen)?;
                let cast = Expr {
                    kind: ExprKind::Cast {
                        expr: Box::new(expr),
                        type_name,
                    },
                    span: self.span_from(start),
                };
                if let Some(collation) = collation {
                    Ok(Expr {
                        kind: ExprKind::Collate {
                            expr: Box::new(cast),
                            collation,
                        },
                        span: self.span_from(start),
                    })
                } else {
                    Ok(cast)
                }
            }
            TokenKind::Keyword(Keyword::Coalesce) => {
                self.bump();
                let args = self.parse_parenthesized_expr_list()?;
                Ok(Expr {
                    kind: ExprKind::Coalesce(args),
                    span: self.span_from(start),
                })
            }
            TokenKind::Keyword(Keyword::NullIf) => {
                self.bump();
                let args = self.parse_parenthesized_expr_list()?;
                let mut iter = args.into_iter();
                match (iter.next(), iter.next()) {
                    (Some(left), Some(right)) => Ok(Expr {
                        kind: ExprKind::NullIf {
                            left: Box::new(left),
                            right: Box::new(right),
                        },
                        span: self.span_from(start),
                    }),
                    _ => Err(self.syntax_error()),
                }
            }
            TokenKind::Keyword(Keyword::Greatest) => {
                self.bump();
                let args = self.parse_parenthesized_expr_list()?;
                Ok(Expr {
                    kind: ExprKind::Greatest(args),
                    span: self.span_from(start),
                })
            }
            TokenKind::Keyword(Keyword::Grouping) => {
                self.bump();
                let args = self.parse_parenthesized_expr_list()?;
                Ok(Expr {
                    kind: ExprKind::Grouping(args),
                    span: self.span_from(start),
                })
            }
            TokenKind::Keyword(Keyword::Least) => {
                self.bump();
                let args = self.parse_parenthesized_expr_list()?;
                Ok(Expr {
                    kind: ExprKind::Least(args),
                    span: self.span_from(start),
                })
            }
            TokenKind::Ident(ref word)
                if word == "collation"
                    && matches!(self.token_at(1).kind, TokenKind::Keyword(Keyword::For)) =>
            {
                self.bump();
                self.bump();
                self.expect_punct(Punct::LeftParen)?;
                let expr = self.parse_expr()?;
                self.expect_punct(Punct::RightParen)?;
                Ok(Self::system_function(
                    "collation_for",
                    vec![expr],
                    self.span_from(start),
                ))
            }
            TokenKind::Keyword(Keyword::Array) => self.parse_array_constructor(),
            TokenKind::Keyword(Keyword::Row) => {
                self.bump();
                let items = self.parse_parenthesized_expr_list()?;
                Ok(Expr {
                    kind: ExprKind::Row(items),
                    span: self.span_from(start),
                })
            }
            TokenKind::Keyword(Keyword::Exists) => {
                self.bump();
                self.expect_punct(Punct::LeftParen)?;
                let query = self.parse_select_stmt()?;
                self.expect_punct(Punct::RightParen)?;
                Ok(Expr {
                    kind: ExprKind::Exists(Box::new(query)),
                    span: self.span_from(start),
                })
            }
            TokenKind::Ident(ref word) if word == "interval" && self.starts_interval_literal() => {
                self.parse_interval_literal()
            }
            TokenKind::Ident(_) | TokenKind::QuotedIdent(_) | TokenKind::Keyword(Keyword::Json)
                if self.starts_typed_literal() =>
            {
                self.parse_typed_literal()
            }
            TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => self.parse_identifier_expr(),
            TokenKind::Keyword(keyword) if keyword_can_be_name(keyword) => {
                self.parse_identifier_expr()
            }
            _ => Err(self.syntax_error()),
        }
    }

    /// Parses the optional fractional-seconds precision `(p)` of a datetime
    /// value expression such as `CURRENT_TIMESTAMP(3)`.
    fn parse_datetime_precision(&mut self) -> Result<Option<u32>, ParseError> {
        if !self.eat_punct(Punct::LeftParen) {
            return Ok(None);
        }
        let token = self.peek().clone();
        let TokenKind::Number(text) = &token.kind else {
            return Err(self.syntax_error());
        };
        let precision: u32 = text.parse().map_err(|_| {
            ParseError::new(
                "precision must be an integer between 0 and 6",
                token.span.start,
                token.describe(),
            )
        })?;
        if precision > 6 {
            return Err(ParseError::new(
                format!("precision {precision} must be between 0 and 6"),
                token.span.start,
                token.describe(),
            ));
        }
        self.bump();
        self.expect_punct(Punct::RightParen)?;
        Ok(Some(precision))
    }

    fn starts_interval_literal(&self) -> bool {
        matches!(self.token_at(1).kind, TokenKind::String(_))
            || (matches!(self.token_at(1).kind, TokenKind::Punct(Punct::LeftParen))
                && matches!(self.token_at(2).kind, TokenKind::Number(_))
                && matches!(self.token_at(3).kind, TokenKind::Punct(Punct::RightParen))
                && matches!(self.token_at(4).kind, TokenKind::String(_)))
    }

    fn parse_interval_literal(&mut self) -> Result<Expr, ParseError> {
        let start = self.peek().span.start;
        self.bump();
        let mut precision = if self.eat_punct(Punct::LeftParen) {
            let precision = self.parse_expr()?;
            self.expect_punct(Punct::RightParen)?;
            Some(Box::new(precision))
        } else {
            None
        };
        let value = self.parse_string()?;
        let mut fields = Vec::new();
        loop {
            match self.peek().kind {
                TokenKind::Ident(ref word) if is_interval_field(word) => {
                    fields.push(word.to_ascii_uppercase());
                    self.bump();
                }
                TokenKind::Keyword(Keyword::To) => {
                    fields.push("TO".to_string());
                    self.bump();
                }
                _ => break,
            }
        }
        if precision.is_none()
            && fields.last().is_some_and(|field| field == "SECOND")
            && self.eat_punct(Punct::LeftParen)
        {
            precision = Some(Box::new(self.parse_expr()?));
            self.expect_punct(Punct::RightParen)?;
        }
        Ok(Expr {
            kind: ExprKind::Interval(IntervalLiteral {
                value,
                fields,
                precision,
                span: self.span_from(start),
            }),
            span: self.span_from(start),
        })
    }

    fn starts_typed_literal(&self) -> bool {
        if !matches!(
            self.peek().kind,
            TokenKind::Ident(_) | TokenKind::QuotedIdent(_) | TokenKind::Keyword(Keyword::Json)
        ) {
            return false;
        }
        let mut offset = 1;
        // Skip an optional type modifier list such as the `(2)` in
        // `timestamp(2) without time zone` or `(10, 2)` in `numeric(10, 2)`.
        // Anything other than numeric modifiers means this is a function
        // call, not a typed literal.
        if matches!(
            self.token_at(offset).kind,
            TokenKind::Punct(Punct::LeftParen)
        ) {
            let mut depth = 0usize;
            loop {
                match &self.token_at(offset).kind {
                    TokenKind::Punct(Punct::LeftParen) => depth += 1,
                    TokenKind::Punct(Punct::RightParen) => {
                        depth -= 1;
                        if depth == 0 {
                            offset += 1;
                            break;
                        }
                    }
                    TokenKind::Number(_) | TokenKind::Punct(Punct::Comma) => {}
                    _ => return false,
                }
                offset += 1;
            }
        }
        if matches!(self.token_at(offset).kind, TokenKind::String(_)) {
            return true;
        }
        if matches!(
            self.token_at(offset).kind,
            TokenKind::Keyword(Keyword::With | Keyword::Without)
        ) {
            return matches!(&self.token_at(offset + 1).kind, TokenKind::Ident(word) if word == "time")
                && matches!(
                    self.token_at(offset + 2).kind,
                    TokenKind::Keyword(Keyword::Zone)
                )
                && matches!(self.token_at(offset + 3).kind, TokenKind::String(_));
        }
        false
    }

    fn parse_typed_literal(&mut self) -> Result<Expr, ParseError> {
        let start = self.peek().span.start;
        let type_name = self.parse_type_name()?;
        let value = self.parse_string()?;
        Ok(Expr {
            kind: ExprKind::TypedLiteral(TypedLiteral {
                type_name,
                value,
                span: self.span_from(start),
            }),
            span: self.span_from(start),
        })
    }

    fn parse_parenthesized_expr_list(&mut self) -> Result<Vec<Expr>, ParseError> {
        self.expect_punct(Punct::LeftParen)?;
        let mut items = Vec::new();
        if !self.check_punct(Punct::RightParen) {
            loop {
                items.push(self.parse_expr()?);
                if !self.eat_punct(Punct::Comma) || self.check_punct(Punct::RightParen) {
                    break;
                }
            }
        }
        self.expect_punct(Punct::RightParen)?;
        Ok(items)
    }

    fn looks_like_select(&self) -> bool {
        let mut offset = 0usize;
        while matches!(
            self.token_at(offset).kind,
            TokenKind::Punct(Punct::LeftParen)
        ) {
            offset += 1;
        }
        if !matches!(
            self.token_at(offset).kind,
            TokenKind::Keyword(Keyword::Select | Keyword::Values | Keyword::With | Keyword::Table)
        ) {
            return false;
        }
        if offset == 0 {
            return true;
        }
        // When the query is wrapped in extra parentheses, make sure the
        // matching close paren ends the query body: otherwise constructs like
        // `((SELECT 1) + 1)` are ordinary expressions containing a subquery.
        let mut depth = offset;
        let mut index = offset;
        loop {
            match self.token_at(index).kind {
                TokenKind::Punct(Punct::LeftParen) => depth += 1,
                TokenKind::Punct(Punct::RightParen) => {
                    depth -= 1;
                    if depth == 0 {
                        return matches!(
                            self.token_at(index + 1).kind,
                            TokenKind::Punct(Punct::RightParen)
                                | TokenKind::Keyword(
                                    Keyword::Union
                                        | Keyword::Intersect
                                        | Keyword::Except
                                        | Keyword::Order
                                        | Keyword::Limit
                                        | Keyword::Offset
                                        | Keyword::Fetch
                                )
                        );
                    }
                }
                TokenKind::Eof => return false,
                _ => {}
            }
            index += 1;
        }
    }

    fn parse_parenthesized_expr(&mut self) -> Result<Expr, ParseError> {
        let start = self.peek().span.start;
        self.expect_punct(Punct::LeftParen)?;
        if self.looks_like_select() {
            let query = self.parse_select_stmt()?;
            self.expect_punct(Punct::RightParen)?;
            return Ok(Expr {
                kind: ExprKind::Subquery(Box::new(query)),
                span: self.span_from(start),
            });
        }
        let first = self.parse_expr()?;
        if self.eat_punct(Punct::Comma) {
            let mut items = vec![first];
            loop {
                items.push(self.parse_expr()?);
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            self.expect_punct(Punct::RightParen)?;
            Ok(Expr {
                kind: ExprKind::Row(items),
                span: self.span_from(start),
            })
        } else {
            self.expect_punct(Punct::RightParen)?;
            Ok(Expr {
                kind: ExprKind::Nested(Box::new(first)),
                span: self.span_from(start),
            })
        }
    }

    fn parse_identifier_expr(&mut self) -> Result<Expr, ParseError> {
        let start = self.peek().span.start;
        let mut parts = vec![self.parse_name_ident()?];
        while self.check_punct(Punct::Dot) && self.is_word_like(1) {
            self.bump();
            parts.push(self.parse_word_ident()?);
        }
        let name_span = self.span_from(start);
        if self.check_punct(Punct::LeftParen) {
            let name = ObjectName {
                parts,
                span: name_span,
            };
            return self.parse_function_call(name, start);
        }
        Ok(Expr {
            kind: ExprKind::ColumnRef(ColumnRef { parts }),
            span: name_span,
        })
    }

    fn parse_function_call(
        &mut self,
        mut name: ObjectName,
        start: usize,
    ) -> Result<Expr, ParseError> {
        if name.parts.len() == 1 && !name.parts[0].quoted {
            match name.parts[0].value.as_str() {
                "json_exists" => {
                    return self.parse_json_function(start, JsonFunctionKind::Exists);
                }
                "json_value" => {
                    return self.parse_json_function(start, JsonFunctionKind::Value);
                }
                "json_query" => {
                    return self.parse_json_function(start, JsonFunctionKind::Query);
                }
                "json_table" => return self.parse_json_table(start),
                _ => {}
            }
        }
        self.expect_punct(Punct::LeftParen)?;
        if name.parts.len() == 1 {
            let base = name.parts[0].value.clone();
            let special_syntax = !name.parts[0].quoted;
            if special_syntax
                && matches!(
                    base.as_str(),
                    "json_object" | "json_array" | "json_objectagg" | "json_arrayagg"
                )
            {
                let base_span = name.parts[0].span;
                let (result_name, args, order_by) = self.parse_json_constructor_args(&base)?;
                let call_name = if result_name == base {
                    name
                } else {
                    ObjectName {
                        parts: vec![Ident {
                            value: result_name,
                            quoted: false,
                            span: base_span,
                        }],
                        span: name.span,
                    }
                };
                return self.finish_function_call(
                    call_name, args, false, false, false, order_by, start,
                );
            }
            if base == "make_interval" {
                let all = self.eat_keyword(Keyword::All);
                if all
                    && (self.check_punct(Punct::RightParen)
                        || self.check_operator("*")
                        || self.check_word("variadic"))
                {
                    return Err(self.syntax_error());
                }
                let args = self.parse_make_interval_args(start, all)?;
                return self.finish_function_call(
                    name, args, false, false, false, Vec::new(), start,
                );
            }
            if special_syntax && base == "trim" {
                if self.call_has_named_argument() {
                    return Err(self.syntax_error());
                }
                let (trim_name, args) = self.parse_trim_args()?;
                name.parts[0].value = trim_name;
                Self::qualify_catalog(&mut name);
                return self.finish_function_call(
                    name, args, false, false, false, Vec::new(), start,
                );
            }
            if special_syntax {
                if let Some(args) = self.parse_special_function_args(&base)? {
                    return self.finish_function_call(
                        name, args, false, false, false, Vec::new(), start,
                    );
                }
            }
        }
        let mut distinct = false;
        let mut star = false;
        let mut variadic = false;
        let mut args = Vec::new();
        let mut order_by = Vec::new();
        let all = self.eat_keyword(Keyword::All);
        if all && (self.check_punct(Punct::RightParen) || self.check_operator("*")) {
            return Err(self.syntax_error());
        }
        if !all && self.eat_keyword(Keyword::Distinct) {
            distinct = true;
        }
        if self.check_operator("*")
            && matches!(self.token_at(1).kind, TokenKind::Punct(Punct::RightParen))
        {
            self.bump();
            star = true;
        } else if !self.check_punct(Punct::RightParen) {
            loop {
                if self.eat_word("variadic") {
                    if all {
                        return Err(self.syntax_error());
                    }
                    variadic = true;
                }
                if self.starts_named_argument() {
                    let name = self.parse_word_ident()?;
                    if !self.eat_operator("=>") {
                        self.expect_punct(Punct::Colon)?;
                        if !self.eat_operator("=") {
                            return Err(self.syntax_error());
                        }
                    }
                    let value = self.parse_expr()?;
                    args.push(FunctionArg::Named { name, value });
                } else {
                    args.push(FunctionArg::Expr(self.parse_expr()?));
                }
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            if self.eat_keyword(Keyword::Order) {
                self.expect_keyword(Keyword::By)?;
                order_by = self.parse_order_by_list()?;
            }
        }
        self.expect_punct(Punct::RightParen)?;
        self.finish_function_call(name, args, distinct, star, variadic, order_by, start)
    }

    /// Parses the trailing `WITHIN GROUP`, `FILTER` and `OVER` clauses of a
    /// function call and builds its expression.
    #[allow(clippy::too_many_arguments)]
    fn finish_function_call(
        &mut self,
        name: ObjectName,
        args: Vec<FunctionArg>,
        distinct: bool,
        star: bool,
        variadic: bool,
        order_by: Vec<OrderByItem>,
        start: usize,
    ) -> Result<Expr, ParseError> {
        let within_group = if self.eat_keyword(Keyword::Within) {
            self.expect_keyword(Keyword::Group)?;
            self.expect_punct(Punct::LeftParen)?;
            self.expect_keyword(Keyword::Order)?;
            self.expect_keyword(Keyword::By)?;
            let items = self.parse_order_by_list()?;
            self.expect_punct(Punct::RightParen)?;
            items
        } else {
            Vec::new()
        };
        let filter = if self.eat_keyword(Keyword::Filter) {
            self.expect_punct(Punct::LeftParen)?;
            self.expect_keyword(Keyword::Where)?;
            let filter = self.parse_expr()?;
            self.expect_punct(Punct::RightParen)?;
            Some(Box::new(filter))
        } else {
            None
        };
        let over = if self.eat_keyword(Keyword::Over) {
            if self.eat_punct(Punct::LeftParen) {
                let spec = self.parse_window_spec()?;
                self.expect_punct(Punct::RightParen)?;
                Some(Box::new(WindowRef::Spec(spec)))
            } else {
                Some(Box::new(WindowRef::Named(self.parse_ident()?)))
            }
        } else {
            None
        };
        let span = self.span_from(start);
        Ok(Expr {
            kind: ExprKind::Function(FunctionCall {
                name,
                args,
                distinct,
                star,
                variadic,
                order_by,
                within_group,
                filter,
                over,
                span,
            }),
            span,
        })
    }

    /// Returns whether token `offset` can be an argument name. Keywords are
    /// accepted because documented parameter names such as `from` and `for`
    /// are keywords in SQL.
    fn is_argument_name_at(&self, offset: usize) -> bool {
        matches!(
            self.token_at(offset).kind,
            TokenKind::Ident(_)
                | TokenKind::QuotedIdent(_)
                | TokenKind::Keyword(_)
        )
    }

    /// Returns whether the tokens at `offset` begin a named argument
    /// (`name => expr` or `name := expr`).
    fn named_argument_at(&self, offset: usize) -> bool {
        if !self.is_argument_name_at(offset) {
            return false;
        }
        match &self.token_at(offset + 1).kind {
            TokenKind::Operator(op) if op == "=>" => true,
            TokenKind::Punct(Punct::Colon) => matches!(
                &self.token_at(offset + 2).kind,
                TokenKind::Operator(op) if op == "="
            ),
            _ => false,
        }
    }

    /// Returns whether the next tokens begin a named argument (`name => expr`
    /// or `name := expr`).
    fn starts_named_argument(&self) -> bool {
        self.named_argument_at(0)
    }

    /// Returns whether the argument list starting at the current token (just
    /// after `(`) contains a named argument at the top level.
    fn call_has_named_argument(&self) -> bool {
        let mut offset = 0usize;
        let mut depth = 0usize;
        loop {
            match &self.token_at(offset).kind {
                TokenKind::Eof => return false,
                TokenKind::Punct(Punct::LeftParen) | TokenKind::Punct(Punct::LeftBracket) => {
                    depth += 1;
                }
                TokenKind::Punct(Punct::RightParen) | TokenKind::Punct(Punct::RightBracket) => {
                    if depth == 0 {
                        return false;
                    }
                    depth -= 1;
                }
                _ if depth == 0 => {
                    if self.named_argument_at(offset) {
                        return true;
                    }
                }
                _ => {}
            }
            offset += 1;
        }
    }

    /// Parses the argument list of `make_interval`, supporting PostgreSQL's
    /// named-argument notation (`days => 2`, `days := 2`) by placing every
    /// argument in its positional slot and filling omitted parameters with 0.
    fn parse_make_interval_args(
        &mut self,
        start: usize,
        all: bool,
    ) -> Result<Vec<FunctionArg>, ParseError> {
        const PARAMETERS: [&str; 7] = [
            "years", "months", "weeks", "days", "hours", "mins", "secs",
        ];
        let mut positional: Vec<Expr> = Vec::new();
        let mut named: Vec<Option<Expr>> = vec![None; PARAMETERS.len()];
        let mut has_named = false;
        if !self.check_punct(Punct::RightParen) {
            loop {
                if self.starts_named_argument() {
                    has_named = true;
                    let parameter = self.parse_word_ident()?;
                    if !self.eat_operator("=>") {
                        self.expect_punct(Punct::Colon)?;
                        if !self.eat_operator("=") {
                            return Err(self.syntax_error());
                        }
                    }
                    let index = PARAMETERS
                        .iter()
                        .position(|candidate| *candidate == parameter.value)
                        .ok_or_else(|| {
                            ParseError::new(
                                format!(
                                    "function make_interval has no parameter named \"{}\"",
                                    parameter.value
                                ),
                                parameter.span.start,
                                parameter.value.clone(),
                            )
                        })?;
                    if named[index].is_some() {
                        return Err(ParseError::new(
                            format!("argument name \"{}\" used more than once", parameter.value),
                            parameter.span.start,
                            parameter.value.clone(),
                        ));
                    }
                    named[index] = Some(self.parse_expr()?);
                } else {
                    let value = self.parse_expr()?;
                    if has_named {
                        return Err(self.syntax_error());
                    }
                    positional.push(value);
                }
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
                if self.check_punct(Punct::RightParen) {
                    if all {
                        return Err(self.syntax_error());
                    }
                    break;
                }
            }
        }
        self.expect_punct(Punct::RightParen)?;
        if !has_named {
            return Ok(positional.into_iter().map(FunctionArg::Expr).collect());
        }
        if positional.len() > PARAMETERS.len() {
            return Err(self.syntax_error());
        }
        for (index, value) in positional.into_iter().enumerate() {
            if named[index].is_some() {
                return Err(self.syntax_error());
            }
            named[index] = Some(value);
        }
        let span = self.span_from(start);
        let mut args = Vec::with_capacity(PARAMETERS.len());
        for value in named {
            let value = value.unwrap_or_else(|| Expr {
                kind: ExprKind::Literal(Literal::Number("0".to_owned())),
                span,
            });
            args.push(FunctionArg::Expr(value));
        }
        Ok(args)
    }

    /// Returns whether the next tokens begin an `ON NULL` clause of a SQL/JSON
    /// constructor.
    fn check_json_on_null_clause(&self) -> bool {
        (self.check_word("null") || self.check_word("absent"))
            && self.word_eq_at(1, "on")
    }

    /// Returns whether the next tokens begin a `UNIQUE KEYS` clause of a
    /// SQL/JSON constructor.
    fn check_json_unique_clause(&self) -> bool {
        self.check_keyword(Keyword::With) || self.check_keyword(Keyword::Without)
    }

    /// Parses the `{ NULL | ABSENT } ON NULL` and `{ WITH | WITHOUT } UNIQUE
    /// [KEYS]` clauses of a SQL/JSON constructor.
    fn parse_json_constructor_clauses(
        &mut self,
        absent_on_null: &mut bool,
        unique_keys: &mut bool,
    ) -> Result<(), ParseError> {
        loop {
            if self.check_json_on_null_clause() {
                let absent = self.eat_word("absent");
                if !absent {
                    let _ = self.eat_word("null");
                }
                self.expect_word("on")?;
                self.expect_keyword(Keyword::Null)?;
                *absent_on_null = absent;
            } else if self.eat_keyword(Keyword::With) {
                self.expect_keyword(Keyword::Unique)?;
                let _ = self.eat_word("keys");
                *unique_keys = true;
            } else if self.eat_keyword(Keyword::Without) {
                self.expect_keyword(Keyword::Unique)?;
                let _ = self.eat_word("keys");
                *unique_keys = false;
            } else {
                break;
            }
        }
        Ok(())
    }

    /// Parses the argument list of a SQL/JSON constructor. The caller has
    /// already consumed `(`. Returns the function to call, its arguments and
    /// any `ORDER BY` written inside an aggregate's argument list.
    fn parse_json_constructor_args(
        &mut self,
        base: &str,
    ) -> Result<(String, Vec<FunctionArg>, Vec<OrderByItem>), ParseError> {
        let mut absent_on_null = false;
        let mut unique_keys = true;
        let mut args: Vec<Expr> = Vec::new();
        let mut order_by = Vec::new();
        match base {
            "json_object" => {
                loop {
                    if self.check_punct(Punct::RightParen)
                        || self.check_json_on_null_clause()
                        || self.check_json_unique_clause()
                    {
                        break;
                    }
                    let key = self.parse_expr()?;
                    if args.is_empty() && self.check_punct(Punct::RightParen) {
                        args.push(key);
                        break;
                    }
                    if self.eat_punct(Punct::Colon) || self.eat_word("value") {
                        let value = self.parse_expr()?;
                        args.push(key);
                        args.push(value);
                    } else if self.eat_punct(Punct::Comma) {
                        let value = self.parse_expr()?;
                        args.push(key);
                        args.push(value);
                    } else {
                        return Err(self.syntax_error());
                    }
                    if self.eat_punct(Punct::Comma) {
                        continue;
                    }
                    if !self.check_punct(Punct::RightParen)
                        && !self.check_json_on_null_clause()
                        && !self.check_json_unique_clause()
                    {
                        return Err(self.syntax_error());
                    }
                }
                self.parse_json_constructor_clauses(&mut absent_on_null, &mut unique_keys)?;
                self.expect_punct(Punct::RightParen)?;
                let name = match (absent_on_null, unique_keys) {
                    (false, true) => "json_object",
                    (false, false) => "json_object_without_unique_keys",
                    (true, true) => "json_object_absent_on_null",
                    (true, false) => "json_object_absent_on_null_without_unique_keys",
                };
                Ok((
                    name.to_owned(),
                    args.into_iter().map(FunctionArg::Expr).collect(),
                    Vec::new(),
                ))
            }
            "json_array" => {
                if self.looks_like_select() {
                    let previous = self.stop_at_json_absent;
                    self.stop_at_json_absent = true;
                    let query = self.parse_select_stmt();
                    self.stop_at_json_absent = previous;
                    let query = query?;
                    let span = query.span;
                    self.parse_json_constructor_clauses(&mut absent_on_null, &mut unique_keys)?;
                    self.expect_punct(Punct::RightParen)?;
                    let name = if absent_on_null {
                        "json_array_from_array_absent_on_null"
                    } else {
                        "json_array_from_array"
                    };
                    return Ok((
                        name.to_owned(),
                        vec![FunctionArg::Expr(Expr {
                            kind: ExprKind::ArraySubquery(Box::new(query)),
                            span,
                        })],
                        Vec::new(),
                    ));
                }
                loop {
                    if self.check_punct(Punct::RightParen)
                        || self.check_json_on_null_clause()
                        || self.check_json_unique_clause()
                    {
                        break;
                    }
                    args.push(self.parse_expr()?);
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
                self.parse_json_constructor_clauses(&mut absent_on_null, &mut unique_keys)?;
                self.expect_punct(Punct::RightParen)?;
                let name = if absent_on_null {
                    "json_array_absent_on_null"
                } else {
                    "json_array"
                };
                Ok((
                    name.to_owned(),
                    args.into_iter().map(FunctionArg::Expr).collect(),
                    Vec::new(),
                ))
            }
            "json_objectagg" => {
                let key = self.parse_expr()?;
                if self.eat_punct(Punct::Colon) || self.eat_word("value") {
                    let value = self.parse_expr()?;
                    args.push(key);
                    args.push(value);
                } else if self.eat_punct(Punct::Comma) {
                    let value = self.parse_expr()?;
                    args.push(key);
                    args.push(value);
                } else {
                    return Err(self.syntax_error());
                }
                if self.eat_keyword(Keyword::Order) {
                    self.expect_keyword(Keyword::By)?;
                    order_by = self.parse_order_by_list()?;
                }
                self.parse_json_constructor_clauses(&mut absent_on_null, &mut unique_keys)?;
                self.expect_punct(Punct::RightParen)?;
                let name = if absent_on_null {
                    "json_objectagg_strict"
                } else {
                    "json_objectagg"
                };
                Ok((
                    name.to_owned(),
                    args.into_iter().map(FunctionArg::Expr).collect(),
                    order_by,
                ))
            }
            "json_arrayagg" => {
                args.push(self.parse_expr()?);
                if self.eat_keyword(Keyword::Order) {
                    self.expect_keyword(Keyword::By)?;
                    order_by = self.parse_order_by_list()?;
                }
                self.parse_json_constructor_clauses(&mut absent_on_null, &mut unique_keys)?;
                self.expect_punct(Punct::RightParen)?;
                let name = if absent_on_null {
                    "json_arrayagg_strict"
                } else {
                    "json_arrayagg"
                };
                Ok((
                    name.to_owned(),
                    args.into_iter().map(FunctionArg::Expr).collect(),
                    order_by,
                ))
            }
            _ => Err(self.syntax_error()),
        }
    }

    /// Parses the SQL-standard `TRIM` syntax and returns the concrete trim
    /// function (`btrim`/`ltrim`/`rtrim`) together with its arguments.
    ///
    /// Like PostgreSQL's grammar, `TRIM(characters FROM string)` is reordered
    /// to `(string, characters)`, while the comma form keeps source order.
    /// The caller has already consumed the opening parenthesis.
    fn parse_trim_args(&mut self) -> Result<(String, Vec<FunctionArg>), ParseError> {
        let function = if self.eat_word("leading") {
            "ltrim"
        } else if self.eat_word("trailing") {
            "rtrim"
        } else {
            let _ = self.eat_word("both");
            "btrim"
        };

        let mut args = Vec::new();
        if self.eat_keyword(Keyword::From) {
            loop {
                args.push(FunctionArg::Expr(self.parse_expr()?));
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        } else if !self.check_punct(Punct::RightParen) {
            let first = self.parse_expr()?;
            if self.eat_keyword(Keyword::From) {
                // The expression before FROM is the trim-character set;
                // PostgreSQL appends it after the string arguments.
                loop {
                    args.push(FunctionArg::Expr(self.parse_expr()?));
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
                args.push(FunctionArg::Expr(first));
            } else {
                args.push(FunctionArg::Expr(first));
                while self.eat_punct(Punct::Comma) {
                    args.push(FunctionArg::Expr(self.parse_expr()?));
                }
            }
        }
        if args.is_empty() {
            return Err(self.syntax_error());
        }
        self.expect_punct(Punct::RightParen)?;
        Ok((function.to_owned(), args))
    }

    /// Parses the PostgreSQL-specific argument syntax of `EXTRACT`,
    /// `SUBSTRING`, `POSITION` and `OVERLAY`. The caller has already
    /// consumed the opening parenthesis.
    fn parse_special_function_args(
        &mut self,
        name: &str,
    ) -> Result<Option<Vec<FunctionArg>>, ParseError> {
        if self.call_has_named_argument() {
            return Ok(None);
        }
        let arg = FunctionArg::Expr;
        match name {
            "extract" => {
                let field = self.parse_word_ident()?;
                let field_span = field.span;
                let field = field.value.to_ascii_lowercase();
                self.expect_keyword(Keyword::From)?;
                let source = self.parse_expr()?;
                self.expect_punct(Punct::RightParen)?;
                Ok(Some(vec![
                    arg(Expr {
                        kind: ExprKind::Literal(crate::ast::Literal::String(field)),
                        span: field_span,
                    }),
                    arg(source),
                ]))
            }
            "substring" => {
                let first = self.parse_other_operator()?;
                if self.eat_keyword(Keyword::From) {
                    let mut args = vec![arg(first)];
                    args.push(arg(self.parse_expr()?));
                    if self.eat_keyword(Keyword::For) {
                        args.push(arg(self.parse_expr()?));
                    }
                    self.expect_punct(Punct::RightParen)?;
                    Ok(Some(args))
                } else if self.eat_keyword(Keyword::For) {
                    let args = vec![arg(first), arg(self.parse_expr()?)];
                    self.expect_punct(Punct::RightParen)?;
                    Ok(Some(args))
                } else if self.eat_word("similar") {
                    let pattern = self.parse_expr()?;
                    self.expect_word("escape")?;
                    let escape = self.parse_expr()?;
                    self.expect_punct(Punct::RightParen)?;
                    Ok(Some(vec![arg(first), arg(pattern), arg(escape)]))
                } else {
                    let mut args = vec![arg(first)];
                    while self.eat_punct(Punct::Comma) {
                        args.push(arg(self.parse_expr()?));
                    }
                    self.expect_punct(Punct::RightParen)?;
                    Ok(Some(args))
                }
            }
            "position" => {
                let first = self.parse_additive()?;
                if self.eat_keyword(Keyword::In) {
                    let second = self.parse_expr()?;
                    self.expect_punct(Punct::RightParen)?;
                    Ok(Some(vec![arg(first), arg(second)]))
                } else {
                    let mut args = vec![arg(first)];
                    while self.eat_punct(Punct::Comma) {
                        args.push(arg(self.parse_expr()?));
                    }
                    self.expect_punct(Punct::RightParen)?;
                    Ok(Some(args))
                }
            }
            "overlay" => {
                let base = self.parse_expr()?;
                self.expect_word("placing")?;
                let replacement = self.parse_expr()?;
                self.expect_keyword(Keyword::From)?;
                let mut args = vec![arg(base), arg(replacement), arg(self.parse_expr()?)];
                if self.eat_keyword(Keyword::For) {
                    args.push(arg(self.parse_expr()?));
                }
                self.expect_punct(Punct::RightParen)?;
                Ok(Some(args))
            }
            "xmlexists" => {
                let path = self.parse_expr()?;
                let mut args = vec![arg(path)];
                if self.eat_word("passing") {
                    if self.eat_keyword(Keyword::By) {
                        if !self.eat_word("ref") && !self.eat_word("value") {
                            return Err(self.syntax_error());
                        }
                    }
                    args.push(arg(self.parse_expr()?));
                    if self.eat_keyword(Keyword::By) {
                        if !self.eat_word("ref") && !self.eat_word("value") {
                            return Err(self.syntax_error());
                        }
                    }
                } else {
                    while self.eat_punct(Punct::Comma) {
                        args.push(arg(self.parse_expr()?));
                    }
                }
                self.expect_punct(Punct::RightParen)?;
                Ok(Some(args))
            }
            "xmlelement" => {
                if self.check_word("name") {
                    self.bump();
                }
                let name = self.parse_word_ident()?;
                let name_span = name.span;
                let mut args = vec![arg(Expr {
                    kind: ExprKind::ColumnRef(ColumnRef { parts: vec![name] }),
                    span: name_span,
                })];
                while self.eat_punct(Punct::Comma) {
                    if self.check_word("xmlattributes") {
                        let attributes = self.parse_xml_attributes()?;
                        args.push(arg(attributes));
                    } else {
                        args.push(arg(self.parse_expr()?));
                    }
                }
                self.expect_punct(Punct::RightParen)?;
                Ok(Some(args))
            }
            "xmlforest" => {
                let mut args = Vec::new();
                loop {
                    let expression = self.parse_expr()?;
                    if self.eat_keyword(Keyword::As) {
                        let _alias = self.parse_ident()?;
                    }
                    args.push(arg(expression));
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
                self.expect_punct(Punct::RightParen)?;
                Ok(Some(args))
            }
            "xmlparse" => {
                let mode = self.parse_word_ident()?;
                let mode_span = mode.span;
                let mut args = vec![arg(Expr {
                    kind: ExprKind::ColumnRef(ColumnRef { parts: vec![mode] }),
                    span: mode_span,
                })];
                args.push(arg(self.parse_expr()?));
                if self.eat_word("preserve") || self.eat_word("strip") {
                    let _ = self.eat_word("whitespace");
                }
                self.expect_punct(Punct::RightParen)?;
                Ok(Some(args))
            }
            "xmlpi" => {
                if self.check_word("name") {
                    self.bump();
                }
                let name = self.parse_word_ident()?;
                let name_span = name.span;
                let mut args = vec![arg(Expr {
                    kind: ExprKind::ColumnRef(ColumnRef { parts: vec![name] }),
                    span: name_span,
                })];
                if self.eat_punct(Punct::Comma) {
                    args.push(arg(self.parse_expr()?));
                }
                self.expect_punct(Punct::RightParen)?;
                Ok(Some(args))
            }
            "xmlroot" => {
                let mut args = vec![arg(self.parse_expr()?)];
                if self.eat_punct(Punct::Comma) {
                    loop {
                        if self.eat_word("version") {
                            if self.eat_keyword(Keyword::No) {
                                self.expect_word("value")?;
                                args.push(arg(Expr {
                                    kind: ExprKind::Literal(crate::ast::Literal::Null),
                                    span: self.peek().span,
                                }));
                            } else if self.check_punct(Punct::Comma)
                                || self.check_punct(Punct::RightParen)
                            {
                                args.push(arg(Expr {
                                    kind: ExprKind::Literal(crate::ast::Literal::Null),
                                    span: self.peek().span,
                                }));
                            } else {
                                args.push(arg(self.parse_expr()?));
                            }
                        } else if self.eat_word("standalone") {
                            if self.check_word("yes") || self.check_word("no") {
                                let word = self.parse_word_ident()?;
                                let span = word.span;
                                let _ = self.eat_word("value");
                                args.push(arg(Expr {
                                    kind: ExprKind::ColumnRef(ColumnRef { parts: vec![word] }),
                                    span,
                                }));
                            } else if self.eat_keyword(Keyword::No) {
                                self.expect_word("value")?;
                                args.push(arg(Expr {
                                    kind: ExprKind::Literal(crate::ast::Literal::Null),
                                    span: self.peek().span,
                                }));
                            } else {
                                args.push(arg(Expr {
                                    kind: ExprKind::Literal(crate::ast::Literal::Null),
                                    span: self.peek().span,
                                }));
                            }
                        } else {
                            args.push(arg(self.parse_expr()?));
                        }
                        if !self.eat_punct(Punct::Comma) {
                            break;
                        }
                    }
                }
                self.expect_punct(Punct::RightParen)?;
                Ok(Some(args))
            }
            "xmlserialize" => {
                let mode = self.parse_word_ident()?;
                let mode_span = mode.span;
                let mut args = vec![arg(Expr {
                    kind: ExprKind::ColumnRef(ColumnRef { parts: vec![mode] }),
                    span: mode_span,
                })];
                args.push(arg(self.parse_expr()?));
                self.expect_keyword(Keyword::As)?;
                let _type_name = self.parse_type_name()?;
                self.expect_punct(Punct::RightParen)?;
                Ok(Some(args))
            }
            _ => Ok(None),
        }
    }

    /// Parses `XMLATTRIBUTES (expr [AS name], ...)` inside `XMLELEMENT`.
    fn parse_xml_attributes(&mut self) -> Result<Expr, ParseError> {
        let start = self.peek().span.start;
        self.bump();
        self.expect_punct(Punct::LeftParen)?;
        let mut args = Vec::new();
        if !self.check_punct(Punct::RightParen) {
            loop {
                let expression = self.parse_expr()?;
                if self.eat_keyword(Keyword::As) {
                    let _alias = self.parse_ident()?;
                }
                args.push(FunctionArg::Expr(expression));
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        }
        self.expect_punct(Punct::RightParen)?;
        let span = self.span_from(start);
        Ok(Expr {
            kind: ExprKind::Function(FunctionCall {
                name: ObjectName {
                    parts: vec![Ident {
                        value: "xmlattributes".to_owned(),
                        quoted: false,
                        span,
                    }],
                    span,
                },
                args,
                distinct: false,
                star: false,
                variadic: false,
                order_by: Vec::new(),
                within_group: Vec::new(),
                filter: None,
                over: None,
                span,
            }),
            span,
        })
    }

    fn parse_json_function(
        &mut self,
        start: usize,
        kind: JsonFunctionKind,
    ) -> Result<Expr, ParseError> {
        self.expect_punct(Punct::LeftParen)?;
        let context = Box::new(self.parse_expr()?);
        self.expect_punct(Punct::Comma)?;
        let path = Box::new(self.parse_expr()?);
        let returning = if self.eat_keyword(Keyword::Returning) {
            Some(self.parse_simple_type_name()?)
        } else {
            None
        };
        let format_json = if self.eat_word("format") {
            self.expect_keyword(Keyword::Json)?;
            true
        } else {
            false
        };
        let mut on_empty = None;
        let mut on_error = None;
        while !self.check_punct(Punct::RightParen) {
            let behavior = self.parse_json_behavior()?;
            self.expect_keyword(Keyword::On)?;
            if self.eat_word("empty") {
                on_empty = Some(behavior);
            } else if self.eat_word("error") {
                on_error = Some(behavior);
            } else {
                return Err(self.syntax_error());
            }
        }
        self.expect_punct(Punct::RightParen)?;
        Ok(Expr {
            kind: ExprKind::JsonFunction(Box::new(JsonFunction {
                kind,
                context,
                path,
                returning,
                format_json,
                on_empty,
                on_error,
                span: self.span_from(start),
            })),
            span: self.span_from(start),
        })
    }

    fn parse_json_table(&mut self, start: usize) -> Result<Expr, ParseError> {
        self.expect_punct(Punct::LeftParen)?;
        let context = Box::new(self.parse_expr()?);
        self.expect_punct(Punct::Comma)?;
        let path = Box::new(self.parse_expr()?);
        if self.eat_keyword(Keyword::As) {
            let _ = self.parse_ident()?;
        }
        let mut columns = Vec::new();
        if self.eat_word("columns") {
            self.expect_punct(Punct::LeftParen)?;
            if !self.check_punct(Punct::RightParen) {
                loop {
                    columns.push(self.parse_json_table_column()?);
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightParen)?;
        }
        let mut on_error = None;
        while !self.check_punct(Punct::RightParen) {
            let behavior = self.parse_json_behavior()?;
            self.expect_keyword(Keyword::On)?;
            if self.eat_word("error") {
                on_error = Some(behavior);
            } else {
                return Err(self.syntax_error());
            }
        }
        self.expect_punct(Punct::RightParen)?;
        Ok(Expr {
            kind: ExprKind::JsonTable(Box::new(JsonTableExpr {
                context,
                path,
                columns,
                on_error,
                span: self.span_from(start),
            })),
            span: self.span_from(start),
        })
    }

    fn parse_json_table_column(&mut self) -> Result<JsonTableColumn, ParseError> {
        let start = self.peek().span.start;
        let name = self.parse_ident()?;
        if self.eat_keyword(Keyword::For) {
            self.expect_word("ordinality")?;
            return Ok(JsonTableColumn {
                name,
                type_name: None,
                path: None,
                ordinality: true,
                on_empty: None,
                on_error: None,
                span: self.span_from(start),
            });
        }
        let type_name = Some(self.parse_simple_type_name()?);
        if self.eat_word("format") {
            self.expect_keyword(Keyword::Json)?;
        }
        let path = if self.eat_word("path") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let mut on_empty = None;
        let mut on_error = None;
        while !self.check_punct(Punct::Comma) && !self.check_punct(Punct::RightParen) {
            let behavior = self.parse_json_behavior()?;
            self.expect_keyword(Keyword::On)?;
            if self.eat_word("empty") {
                on_empty = Some(behavior);
            } else if self.eat_word("error") {
                on_error = Some(behavior);
            } else {
                return Err(self.syntax_error());
            }
        }
        Ok(JsonTableColumn {
            name,
            type_name,
            path,
            ordinality: false,
            on_empty,
            on_error,
            span: self.span_from(start),
        })
    }

    fn parse_json_behavior(&mut self) -> Result<JsonBehavior, ParseError> {
        let start = self.peek().span.start;
        let (kind, expr) = if self.eat_word("error") {
            (JsonBehaviorKind::Error, None)
        } else if self.eat_word("null") {
            (JsonBehaviorKind::Null, None)
        } else if self.eat_word("default") {
            (
                JsonBehaviorKind::Default,
                Some(Box::new(self.parse_expr()?)),
            )
        } else if self.eat_word("empty") {
            if self.eat_word("array") {
                (JsonBehaviorKind::EmptyArray, None)
            } else if self.eat_word("object") {
                (JsonBehaviorKind::EmptyObject, None)
            } else {
                (JsonBehaviorKind::Empty, None)
            }
        } else if self.eat_word("true") {
            (JsonBehaviorKind::True, None)
        } else if self.eat_word("false") {
            (JsonBehaviorKind::False, None)
        } else if self.eat_word("unknown") {
            (JsonBehaviorKind::Unknown, None)
        } else {
            return Err(self.syntax_error());
        };
        Ok(JsonBehavior {
            kind,
            expr,
            span: self.span_from(start),
        })
    }

    fn parse_simple_type_name(&mut self) -> Result<TypeName, ParseError> {
        let start = self.peek().span.start;
        let word = match self.peek().kind {
            TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => self.parse_ident()?.value,
            TokenKind::Keyword(keyword) => {
                self.bump();
                keyword.as_str().to_ascii_lowercase()
            }
            _ => return Err(self.syntax_error()),
        };
        let mut modifiers = Vec::new();
        if self.eat_punct(Punct::LeftParen) {
            if !self.check_punct(Punct::RightParen) {
                loop {
                    modifiers.push(self.parse_expr()?);
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightParen)?;
        }
        let mut array_dims = Vec::new();
        while self.eat_punct(Punct::LeftBracket) {
            if self.eat_punct(Punct::RightBracket) {
                array_dims.push(None);
            } else {
                let bound = self.parse_expr()?;
                self.expect_punct(Punct::RightBracket)?;
                array_dims.push(Some(bound));
            }
        }
        Ok(TypeName {
            words: vec![word],
            modifiers,
            array_dims,
            span: self.span_from(start),
        })
    }

    fn parse_window_spec(&mut self) -> Result<WindowSpec, ParseError> {
        let start = self.peek().span.start;
        let base = if self.is_ident_like(0) {
            Some(self.parse_ident()?)
        } else {
            None
        };
        let mut partition_by = Vec::new();
        if self.eat_keyword(Keyword::Partition) {
            self.expect_keyword(Keyword::By)?;
            partition_by = self.parse_expr_list()?;
        }
        let mut order_by = Vec::new();
        if self.eat_keyword(Keyword::Order) {
            self.expect_keyword(Keyword::By)?;
            order_by = self.parse_order_by_list()?;
        }
        let frame = self.parse_window_frame()?;
        Ok(WindowSpec {
            base,
            partition_by,
            order_by,
            frame,
            span: self.span_from(start),
        })
    }

    fn parse_window_frame(&mut self) -> Result<Option<WindowFrame>, ParseError> {
        let start = self.peek().span.start;
        let mode = if self.eat_keyword(Keyword::Rows) {
            Some(FrameMode::Rows)
        } else if self.eat_keyword(Keyword::Range) {
            Some(FrameMode::Range)
        } else if self.eat_keyword(Keyword::Groups) {
            Some(FrameMode::Groups)
        } else {
            None
        };
        let Some(mode) = mode else {
            return Ok(None);
        };
        let (start_bound, end) = if self.eat_keyword(Keyword::Between) {
            let start_bound = self.parse_frame_bound()?;
            self.expect_keyword(Keyword::And)?;
            (start_bound, Some(self.parse_frame_bound()?))
        } else {
            (self.parse_frame_bound()?, None)
        };
        let exclusion = if self.eat_keyword(Keyword::Exclude) {
            if self.eat_keyword(Keyword::Current) {
                self.expect_keyword(Keyword::Row)?;
                Some(FrameExclusion::CurrentRow)
            } else if self.eat_keyword(Keyword::Group) {
                Some(FrameExclusion::Group)
            } else if self.eat_keyword(Keyword::Ties) {
                Some(FrameExclusion::Ties)
            } else {
                self.expect_keyword(Keyword::No)?;
                self.expect_keyword(Keyword::Others)?;
                Some(FrameExclusion::NoOthers)
            }
        } else {
            None
        };
        Ok(Some(WindowFrame {
            mode,
            start: start_bound,
            end,
            exclusion,
            span: self.span_from(start),
        }))
    }

    fn parse_frame_bound(&mut self) -> Result<FrameBound, ParseError> {
        if self.eat_keyword(Keyword::Unbounded) {
            if self.eat_keyword(Keyword::Preceding) {
                Ok(FrameBound::UnboundedPreceding)
            } else {
                self.expect_keyword(Keyword::Following)?;
                Ok(FrameBound::UnboundedFollowing)
            }
        } else if self.eat_keyword(Keyword::Current) {
            self.expect_keyword(Keyword::Row)?;
            Ok(FrameBound::CurrentRow)
        } else {
            let expr = self.parse_other_operator()?;
            if self.eat_keyword(Keyword::Preceding) {
                Ok(FrameBound::Preceding(Box::new(expr)))
            } else {
                self.expect_keyword(Keyword::Following)?;
                Ok(FrameBound::Following(Box::new(expr)))
            }
        }
    }

    fn parse_array_constructor(&mut self) -> Result<Expr, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Array)?;
        if self.eat_punct(Punct::LeftBracket) {
            let mut elements = Vec::new();
            if !self.check_punct(Punct::RightBracket) {
                loop {
                    elements.push(self.parse_array_element()?);
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightBracket)?;
            Ok(Expr {
                kind: ExprKind::Array(elements),
                span: self.span_from(start),
            })
        } else if self.eat_punct(Punct::LeftParen) {
            let query = self.parse_select_stmt()?;
            self.expect_punct(Punct::RightParen)?;
            Ok(Expr {
                kind: ExprKind::ArraySubquery(Box::new(query)),
                span: self.span_from(start),
            })
        } else {
            Err(self.syntax_error())
        }
    }

    fn parse_array_element(&mut self) -> Result<Expr, ParseError> {
        if self.check_punct(Punct::LeftBracket) {
            let start = self.peek().span.start;
            self.bump();
            let mut elements = Vec::new();
            if !self.check_punct(Punct::RightBracket) {
                loop {
                    elements.push(self.parse_array_element()?);
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightBracket)?;
            Ok(Expr {
                kind: ExprKind::Array(elements),
                span: self.span_from(start),
            })
        } else {
            self.parse_expr()
        }
    }

    fn parse_case(&mut self) -> Result<Expr, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Case)?;
        let operand = if self.check_keyword(Keyword::When) {
            None
        } else {
            Some(Box::new(self.parse_expr()?))
        };
        let mut whens = Vec::new();
        while self.check_keyword(Keyword::When) {
            let when_start = self.peek().span.start;
            self.bump();
            let condition = self.parse_expr()?;
            self.expect_keyword(Keyword::Then)?;
            let result = self.parse_expr()?;
            whens.push(WhenClause {
                condition,
                result,
                span: self.span_from(when_start),
            });
        }
        let else_result = if self.eat_keyword(Keyword::Else) {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        self.expect_keyword(Keyword::End)?;
        Ok(Expr {
            kind: ExprKind::Case(CaseExpr {
                operand,
                whens,
                else_result,
            }),
            span: self.span_from(start),
        })
    }

    fn binary(op: BinaryOp, left: Expr, right: Expr, span: Span) -> Expr {
        Expr {
            kind: ExprKind::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            },
            span,
        }
    }

    // -- type names --------------------------------------------------------

    fn parse_type_name(&mut self) -> Result<TypeName, ParseError> {
        let stop_at_json_absent = self.stop_at_json_absent;
        self.parse_type_name_with_stop(move |word| stop_at_json_absent && word == "absent")
    }

    /// Parses a possibly schema-qualified type name without modifiers or
    /// array bounds, as used by `CREATE TABLE ... OF type`.
    fn parse_type_reference(&mut self) -> Result<TypeName, ParseError> {
        let start = self.peek().span.start;
        let mut word = match &self.peek().kind {
            TokenKind::Ident(value) | TokenKind::QuotedIdent(value) => value.clone(),
            TokenKind::Keyword(keyword) => keyword.as_str().to_ascii_lowercase(),
            _ => return Err(self.syntax_error()),
        };
        self.bump();
        while self.eat_punct(Punct::Dot) {
            let part = self.parse_word_ident()?;
            word.push('.');
            word.push_str(&part.value);
        }
        Ok(TypeName {
            words: vec![word],
            modifiers: Vec::new(),
            array_dims: Vec::new(),
            span: self.span_from(start),
        })
    }

    fn parse_type_name_with_stop(
        &mut self,
        stop: impl Fn(&str) -> bool,
    ) -> Result<TypeName, ParseError> {
        let start = self.peek().span.start;
        let quoted = matches!(self.peek().kind, TokenKind::QuotedIdent(_));
        let mut words = Vec::new();
        match &self.peek().kind {
            TokenKind::Ident(value) | TokenKind::QuotedIdent(value) => {
                if stop(value) {
                    return Err(self.syntax_error());
                }
                words.push(value.clone());
            }
            TokenKind::Keyword(keyword) => {
                let word = keyword.as_str().to_ascii_lowercase();
                if stop(&word) {
                    return Err(self.syntax_error());
                }
                words.push(word);
            }
            _ => return Err(self.syntax_error()),
        }
        self.bump();
        let mut qualified = false;
        while self.eat_punct(Punct::Dot) {
            qualified = true;
            let part = self.parse_word_ident()?;
            if let Some(last) = words.last_mut() {
                last.push('.');
                last.push_str(&part.value);
            }
        }

        let base = words[0].clone();
        let special = !quoted && !qualified;
        if special {
            match base.as_str() {
                "double" if self.eat_word("precision") => {
                    words.push("precision".to_owned());
                }
                "character" | "char" | "nchar" | "bit" => {
                    if self.eat_word("varying") {
                        words.push("varying".to_owned());
                    }
                }
                "national" if self.eat_word("character") => {
                    words.push("character".to_owned());
                    if self.eat_word("varying") {
                        words.push("varying".to_owned());
                    }
                }
                "national" if self.eat_word("char") => {
                    words.push("char".to_owned());
                    if self.eat_word("varying") {
                        words.push("varying".to_owned());
                    }
                }
                _ => {}
            }
        }

        let mut modifiers = Vec::new();
        if special && matches!(base.as_str(), "time" | "timestamp") {
            if self.check_punct(Punct::LeftParen) {
                modifiers = self.parse_type_modifiers()?;
            }
            if matches!(self.peek_keyword(), Some(Keyword::With | Keyword::Without))
                && self.word_eq_at(1, "time")
                && self.word_eq_at(2, "zone")
            {
                let qualifier = if self.eat_keyword(Keyword::With) {
                    "with"
                } else {
                    self.expect_keyword(Keyword::Without)?;
                    "without"
                };
                words.push(qualifier.to_owned());
                words.push("time".to_owned());
                self.bump();
                words.push("zone".to_owned());
                self.bump();
            }
        } else if special && base == "interval" {
            if self.check_punct(Punct::LeftParen) {
                modifiers = self.parse_type_modifiers()?;
            } else if let Some(field) = self.peek_word().filter(|word| is_interval_field(word)) {
                words.push(field.clone());
                self.bump();
                if self.eat_keyword(Keyword::To) {
                    let Some(end) = self.peek_word() else {
                        return Err(self.syntax_error());
                    };
                    let valid = matches!(
                        (field.as_str(), end.as_str()),
                        ("year", "month")
                            | ("day", "hour" | "minute" | "second")
                            | ("hour", "minute" | "second")
                            | ("minute", "second")
                    );
                    if !valid {
                        return Err(self.syntax_error());
                    }
                    words.push("to".to_owned());
                    words.push(end);
                    self.bump();
                }
                if words.last().is_some_and(|word| word == "second")
                    && self.check_punct(Punct::LeftParen)
                {
                    modifiers = self.parse_type_modifiers()?;
                }
            }
        } else if self.check_punct(Punct::LeftParen) {
            modifiers = self.parse_type_modifiers()?;
        }
        let mut array_dims = Vec::new();
        if self.eat_keyword(Keyword::Array) {
            if self.check_punct(Punct::LeftBracket) {
                self.parse_type_array_dims(&mut array_dims)?;
            } else {
                array_dims.push(None);
            }
        } else {
            self.parse_type_array_dims(&mut array_dims)?;
        }
        Ok(TypeName {
            words,
            modifiers,
            array_dims,
            span: self.span_from(start),
        })
    }

    fn parse_type_array_dims(
        &mut self,
        array_dims: &mut Vec<Option<Expr>>,
    ) -> Result<(), ParseError> {
        while self.eat_punct(Punct::LeftBracket) {
            if self.eat_punct(Punct::RightBracket) {
                array_dims.push(None);
            } else {
                let bound = self.parse_expr()?;
                self.expect_punct(Punct::RightBracket)?;
                array_dims.push(Some(bound));
            }
        }
        Ok(())
    }

    fn parse_type_modifiers(&mut self) -> Result<Vec<Expr>, ParseError> {
        self.expect_punct(Punct::LeftParen)?;
        let mut modifiers = Vec::new();
        if !self.check_punct(Punct::RightParen) {
            loop {
                modifiers.push(self.parse_expr()?);
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        }
        self.expect_punct(Punct::RightParen)?;
        Ok(modifiers)
    }

    // -- INSERT / UPDATE / DELETE -----------------------------------------

    fn parse_insert(&mut self) -> Result<InsertStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Insert)?;
        let _ = self.eat_keyword(Keyword::Into);
        let table = self.parse_object_name()?;
        let alias = if self.eat_keyword(Keyword::As) {
            Some(self.parse_word_ident()?)
        } else {
            None
        };
        let columns = if self.check_punct(Punct::LeftParen) {
            let saved_index = self.index;
            let saved_prev_end = self.prev_end;
            match self.parse_insert_columns() {
                Ok(columns) => columns,
                Err(_) => {
                    self.index = saved_index;
                    self.prev_end = saved_prev_end;
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let overriding = self.parse_overriding_opt()?;
        let source = if self.check_keyword(Keyword::Values) {
            let query = self.parse_select_stmt()?;
            if matches!(&query.body, SelectBody::Values { .. })
                && query.with.is_none()
                && query.order_by.is_empty()
                && query.limit.is_none()
                && query.offset.is_none()
                && query.fetch.is_none()
                && query.locking.is_empty()
            {
                let SelectBody::Values { rows, .. } = query.body else {
                    unreachable!();
                };
                InsertSource::Values(rows)
            } else {
                InsertSource::Select(Box::new(query))
            }
        } else if self.eat_keyword(Keyword::Default) {
            self.expect_keyword(Keyword::Values)?;
            InsertSource::DefaultValues
        } else {
            InsertSource::Select(Box::new(self.parse_select_stmt()?))
        };
        let on_conflict = self.parse_on_conflict()?;
        let returning = if self.eat_keyword(Keyword::Returning) {
            self.parse_select_items()?
        } else {
            Vec::new()
        };
        Ok(InsertStmt {
            with: None,
            table,
            alias,
            columns,
            overriding,
            source,
            on_conflict,
            returning,
            span: self.span_from(start),
        })
    }

    fn parse_insert_columns(&mut self) -> Result<Vec<Ident>, ParseError> {
        // This production is speculative, so its token consumption must be reversible.
        if !self.eat_punct(Punct::LeftParen) {
            return Err(self.syntax_error());
        }
        let mut columns = Vec::new();
        loop {
            let mut column = self.parse_word_ident()?;
            while self.eat_punct(Punct::Dot) {
                column = self.parse_word_ident()?;
            }
            while self.check_punct(Punct::LeftBracket) {
                self.skip_balanced_brackets()?;
            }
            columns.push(column);
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        if !self.eat_punct(Punct::RightParen) {
            return Err(self.syntax_error());
        }
        Ok(columns)
    }

    fn parse_on_conflict(&mut self) -> Result<Option<OnConflict>, ParseError> {
        if !self.check_keyword(Keyword::On) {
            return Ok(None);
        }
        let start = self.peek().span.start;
        self.bump();
        self.expect_keyword(Keyword::Conflict)?;
        let target = if self.eat_punct(Punct::LeftParen) {
            let mut expressions = Vec::new();
            if !self.check_punct(Punct::RightParen) {
                loop {
                    let expr = self.parse_expr()?;
                    let opclass = if self.is_ident_like(0)
                        && !matches!(self.peek().kind, TokenKind::Keyword(_))
                    {
                        Some(self.parse_word_object_name()?)
                    } else {
                        None
                    };
                    if opclass.is_some() && self.check_punct(Punct::LeftParen) {
                        let _ = self.parse_storage_parameters()?;
                    }
                    expressions.push(ConflictTargetItem { expr, opclass });
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightParen)?;
            let all_simple_columns = expressions.iter().all(|item| {
                item.opclass.is_none()
                    && matches!(
                        &item.expr.kind,
                        ExprKind::ColumnRef(ColumnRef { parts }) if parts.len() == 1
                    )
            });
            if all_simple_columns {
                Some(ConflictTarget::Columns(
                    expressions
                        .into_iter()
                        .map(|item| match item.expr.kind {
                            ExprKind::ColumnRef(column) => column.parts[0].clone(),
                            _ => unreachable!(),
                        })
                        .collect(),
                ))
            } else {
                Some(ConflictTarget::Expressions(expressions))
            }
        } else if self.eat_keyword(Keyword::On) {
            self.expect_keyword(Keyword::Constraint)?;
            Some(ConflictTarget::Constraint(self.parse_ident()?))
        } else {
            None
        };
        let target_where = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        self.expect_keyword(Keyword::Do)?;
        let action = if self.eat_keyword(Keyword::Nothing) {
            ConflictAction::DoNothing
        } else {
            self.expect_keyword(Keyword::Update)?;
            self.expect_keyword(Keyword::Set)?;
            let assignments = self.parse_assignments()?;
            let where_clause = if self.eat_keyword(Keyword::Where) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            ConflictAction::DoUpdate {
                assignments,
                where_clause,
            }
        };
        Ok(Some(OnConflict {
            target,
            target_where,
            action,
            span: self.span_from(start),
        }))
    }

    fn parse_assignments(&mut self) -> Result<Vec<Assignment>, ParseError> {
        let mut assignments = Vec::new();
        loop {
            let start = self.peek().span.start;
            if self.eat_punct(Punct::LeftParen) {
                let mut targets = Vec::new();
                loop {
                    let mut target = vec![self.parse_word_ident()?];
                    while self.eat_punct(Punct::Dot) {
                        target.push(self.parse_word_ident()?);
                    }
                    targets.push((target, Vec::new()));
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
                self.expect_punct(Punct::RightParen)?;
                if !self.eat_operator("=") {
                    return Err(self.syntax_error());
                }
                if self.check_punct(Punct::LeftParen)
                    && matches!(
                        self.token_at(1).kind,
                        TokenKind::Keyword(Keyword::Select | Keyword::With | Keyword::Values)
                    )
                {
                    let value = self.parse_expr()?;
                    for (target, subscripts) in targets {
                        assignments.push(Assignment {
                            target,
                            subscripts,
                            value: value.clone(),
                            span: self.span_from(start),
                        });
                    }
                } else if self.eat_punct(Punct::LeftParen) {
                    let mut values = Vec::new();
                    if !self.check_punct(Punct::RightParen) {
                        loop {
                            values.push(self.parse_expr()?);
                            if !self.eat_punct(Punct::Comma) {
                                break;
                            }
                        }
                    }
                    self.expect_punct(Punct::RightParen)?;
                    for (index, (target, subscripts)) in targets.into_iter().enumerate() {
                        let value = values.get(index).cloned().unwrap_or(Expr {
                            kind: ExprKind::Default,
                            span: self.span_from(start),
                        });
                        assignments.push(Assignment {
                            target,
                            subscripts,
                            value,
                            span: self.span_from(start),
                        });
                    }
                } else {
                    let value = self.parse_expr()?;
                    for (target, subscripts) in targets {
                        assignments.push(Assignment {
                            target,
                            subscripts,
                            value: value.clone(),
                            span: self.span_from(start),
                        });
                    }
                }
            } else {
                let mut target = vec![self.parse_word_ident()?];
                while self.eat_punct(Punct::Dot) {
                    target.push(self.parse_word_ident()?);
                }
                let mut subscripts = Vec::new();
                while self.eat_punct(Punct::LeftBracket) {
                    let lower = if self.check_punct(Punct::RightBracket)
                        || self.check_punct(Punct::Colon)
                    {
                        None
                    } else {
                        Some(Box::new(self.parse_expr()?))
                    };
                    let is_slice = self.eat_punct(Punct::Colon);
                    let upper = if is_slice {
                        if self.check_punct(Punct::RightBracket) {
                            None
                        } else {
                            Some(Box::new(self.parse_expr()?))
                        }
                    } else {
                        None
                    };
                    self.expect_punct(Punct::RightBracket)?;
                    subscripts.push(AssignmentSubscript {
                        lower,
                        upper,
                        is_slice,
                    });
                }
                if !self.eat_operator("=") {
                    return Err(self.syntax_error());
                }
                let value = self.parse_expr()?;
                assignments.push(Assignment {
                    target,
                    subscripts,
                    value,
                    span: self.span_from(start),
                });
            }
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        Ok(assignments)
    }

    fn parse_where_selection(&mut self) -> Result<Option<Expr>, ParseError> {
        if !self.eat_keyword(Keyword::Where) {
            return Ok(None);
        }
        if self.check_keyword(Keyword::Current) && self.word_eq_at(1, "of") {
            let start = self.peek().span.start;
            self.bump();
            self.expect_keyword(Keyword::Of)?;
            let cursor = self.parse_word_ident()?;
            let cursor_span = cursor.span;
            return Ok(Some(Self::system_function(
                "current_of",
                vec![Expr {
                    kind: ExprKind::ColumnRef(ColumnRef {
                        parts: vec![cursor],
                    }),
                    span: cursor_span,
                }],
                self.span_from(start),
            )));
        }
        Ok(Some(self.parse_expr()?))
    }

    fn parse_update(&mut self) -> Result<UpdateStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Update)?;
        let only = self.eat_keyword(Keyword::Only);
        let table = self.parse_object_name()?;
        let alias = self.parse_optional_alias()?;
        self.expect_keyword(Keyword::Set)?;
        let assignments = self.parse_assignments()?;
        let from = if self.eat_keyword(Keyword::From) {
            self.parse_from_list()?
        } else {
            Vec::new()
        };
        let selection = self.parse_where_selection()?;
        let returning = if self.eat_keyword(Keyword::Returning) {
            self.parse_select_items()?
        } else {
            Vec::new()
        };
        Ok(UpdateStmt {
            with: None,
            only,
            table,
            alias,
            assignments,
            from,
            selection,
            returning,
            span: self.span_from(start),
        })
    }

    fn parse_delete(&mut self) -> Result<DeleteStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Delete)?;
        self.expect_keyword(Keyword::From)?;
        let only = self.eat_keyword(Keyword::Only);
        let table = self.parse_object_name()?;
        let alias = self.parse_optional_alias()?;
        let using = if self.eat_keyword(Keyword::Using) {
            self.parse_from_list()?
        } else {
            Vec::new()
        };
        let selection = self.parse_where_selection()?;
        let returning = if self.eat_keyword(Keyword::Returning) {
            self.parse_select_items()?
        } else {
            Vec::new()
        };
        Ok(DeleteStmt {
            with: None,
            only,
            table,
            alias,
            using,
            selection,
            returning,
            span: self.span_from(start),
        })
    }

    fn parse_overriding_opt(&mut self) -> Result<Option<Overriding>, ParseError> {
        if !self.eat_word("overriding") {
            return Ok(None);
        }
        let kind = if self.eat_word("system") {
            Overriding::System
        } else if self.eat_word("user") {
            Overriding::User
        } else {
            return Err(self.syntax_error());
        };
        self.expect_word("value")?;
        Ok(Some(kind))
    }

    fn parse_merge(&mut self) -> Result<MergeStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Merge)?;
        self.expect_keyword(Keyword::Into)?;
        let target = self.parse_object_name()?;
        let target_alias = self.parse_optional_alias()?;
        self.expect_keyword(Keyword::Using)?;
        let source = self.parse_from_relation()?;
        self.expect_keyword(Keyword::On)?;
        let on = self.parse_expr()?;
        let mut whens = Vec::new();
        while self.check_keyword(Keyword::When) {
            whens.push(self.parse_merge_when()?);
        }
        if whens.is_empty() {
            return Err(self.syntax_error());
        }
        let returning = if self.eat_keyword(Keyword::Returning) {
            self.parse_select_items()?
        } else {
            Vec::new()
        };
        Ok(MergeStmt {
            with: None,
            target,
            target_alias,
            source,
            on,
            whens,
            returning,
            span: self.span_from(start),
        })
    }

    fn parse_merge_when(&mut self) -> Result<MergeWhen, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::When)?;
        let matched = if self.eat_keyword(Keyword::Not) {
            self.expect_word("matched")?;
            false
        } else {
            self.expect_word("matched")?;
            true
        };
        let condition = if self.eat_keyword(Keyword::And) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        self.expect_keyword(Keyword::Then)?;
        let action = if self.eat_keyword(Keyword::Update) {
            self.expect_keyword(Keyword::Set)?;
            MergeAction::Update {
                assignments: self.parse_assignments()?,
            }
        } else if self.eat_keyword(Keyword::Delete) {
            MergeAction::Delete
        } else if self.eat_keyword(Keyword::Insert) {
            let columns = if self.eat_punct(Punct::LeftParen) {
                let columns = self.parse_ident_list()?;
                self.expect_punct(Punct::RightParen)?;
                columns
            } else {
                Vec::new()
            };
            let overriding = self.parse_overriding_opt()?;
            self.expect_keyword(Keyword::Values)?;
            self.expect_punct(Punct::LeftParen)?;
            let values = self.parse_expr_list()?;
            self.expect_punct(Punct::RightParen)?;
            MergeAction::Insert {
                columns,
                overriding,
                values,
            }
        } else {
            self.expect_keyword(Keyword::Do)?;
            self.expect_keyword(Keyword::Nothing)?;
            MergeAction::DoNothing
        };
        Ok(MergeWhen {
            matched,
            condition,
            action,
            span: self.span_from(start),
        })
    }

    // -- CREATE / DROP / ALTER / TRUNCATE ----------------------------------

    fn parse_create(&mut self, start: usize) -> Result<Statement, ParseError> {
        self.expect_keyword(Keyword::Create)?;
        let or_replace = if self.eat_keyword(Keyword::Or) {
            self.expect_word("replace")?;
            true
        } else {
            false
        };
        let temporary = self.eat_keyword(Keyword::Temp) || self.eat_keyword(Keyword::Temporary);
        let _ = self.eat_word("unlogged");
        let unique = self.eat_keyword(Keyword::Unique);
        if self.eat_keyword(Keyword::Database) {
            Ok(Statement::CreateDatabase(
                self.parse_create_database(start)?,
            ))
        } else if self.eat_keyword(Keyword::Tablespace) {
            Ok(Statement::CreateTablespace(
                self.parse_create_tablespace(start)?,
            ))
        } else if self.eat_keyword(Keyword::Table) {
            self.parse_create_table(start, temporary)
        } else if self.eat_keyword(Keyword::Index) {
            Ok(Statement::CreateIndex(
                self.parse_create_index(start, unique)?,
            ))
        } else if self.eat_keyword(Keyword::Sequence) {
            Ok(Statement::CreateSequence(
                self.parse_create_sequence(start, temporary)?,
            ))
        } else if self.eat_word("materialized") {
            self.expect_keyword(Keyword::View)?;
            Ok(Statement::CreateMaterializedView(
                self.parse_create_materialized_view(start)?,
            ))
        } else if self.eat_keyword(Keyword::View) {
            Ok(Statement::CreateView(
                self.parse_create_view(start, temporary, or_replace)?,
            ))
        } else if self.eat_word("recursive") {
            self.expect_keyword(Keyword::View)?;
            Ok(Statement::CreateView(
                self.parse_create_view(start, temporary, or_replace)?,
            ))
        } else if self.eat_keyword(Keyword::Schema) {
            Ok(Statement::CreateSchema(self.parse_create_schema(start)?))
        } else if self.eat_keyword(Keyword::Type) {
            Ok(Statement::CreateType(self.parse_create_type(start)?))
        } else if self.eat_keyword(Keyword::Function) {
            Ok(Statement::CreateFunction(
                self.parse_create_function(start, or_replace, false)?,
            ))
        } else if self.eat_word("procedure") {
            Ok(Statement::CreateFunction(
                self.parse_create_function(start, or_replace, true)?,
            ))
        } else if self.eat_word("role") {
            Ok(Statement::CreateRole(self.parse_create_role(start)?))
        } else if (self.check_word("user") && !self.word_eq_at(1, "mapping"))
            || self.check_word("group")
        {
            let login = self.check_word("user");
            self.bump();
            let mut create = self.parse_create_role(start)?;
            let has_login = create
                .options
                .iter()
                .any(|option| option.name == "LOGIN" || option.name == "NOLOGIN");
            if !has_login {
                create.options.push(RoleOption {
                    name: if login { "LOGIN" } else { "NOLOGIN" }.to_owned(),
                    value: None,
                    span: create.span,
                });
            }
            Ok(Statement::CreateRole(create))
        } else if self.eat_word("domain") {
            Ok(Statement::CreateDomain(self.parse_create_domain(start)?))
        } else if self.eat_word("trigger") {
            Ok(Statement::CreateTrigger(self.parse_create_trigger(start)?))
        } else if self.eat_word("publication") {
            Ok(Statement::CreatePublication(
                self.parse_create_publication(start)?,
            ))
        } else if self.eat_word("subscription") {
            Ok(Statement::CreateSubscription(
                self.parse_create_subscription(start)?,
            ))
        } else if self.eat_word("aggregate") {
            Ok(Statement::CreateAggregate(
                self.parse_create_aggregate(start)?,
            ))
        } else if self.eat_word("text") {
            self.expect_word("search")?;
            Ok(Statement::CreateTextSearch(
                self.parse_create_text_search(start)?,
            ))
        } else if self.eat_word("statistics") {
            Ok(Statement::CreateStatistics(
                self.parse_create_statistics(start)?,
            ))
        } else if self.eat_word("cast") {
            Ok(Statement::CreateCast(self.parse_create_cast(start)?))
        } else if self.eat_word("operator") {
            if self.eat_word("class") {
                Ok(Statement::CreateOperatorClass(
                    self.parse_create_operator_class(start)?,
                ))
            } else if self.eat_word("family") {
                Ok(Statement::CreateOperatorFamily(
                    self.parse_create_operator_family(start)?,
                ))
            } else {
                Ok(Statement::CreateOperator(
                    self.parse_create_operator(start)?,
                ))
            }
        } else if self.eat_word("policy") {
            Ok(Statement::CreatePolicy(self.parse_create_policy(start)?))
        } else if self.eat_word("foreign") {
            if self.eat_word("data") {
                self.expect_word("wrapper")?;
                Ok(Statement::CreateForeignDataWrapper(
                    self.parse_create_foreign_data_wrapper(start)?,
                ))
            } else {
                self.expect_keyword(Keyword::Table)?;
                Ok(Statement::CreateForeignTable(
                    self.parse_create_foreign_table(start)?,
                ))
            }
        } else if self.eat_word("extension") {
            Ok(Statement::CreateExtension(
                self.parse_create_extension(start)?,
            ))
        } else if self.eat_word("server") {
            Ok(Statement::CreateServer(self.parse_create_server(start)?))
        } else if self.check_word("user") {
            self.bump();
            self.expect_word("mapping")?;
            Ok(Statement::CreateUserMapping(
                self.parse_create_user_mapping(start)?,
            ))
        } else if self.eat_word("access") {
            self.expect_word("method")?;
            Ok(Statement::CreateAccessMethod(
                self.parse_create_access_method(start)?,
            ))
        } else if self.eat_word("collation") {
            Ok(Statement::CreateCollation(
                self.parse_create_collation(start)?,
            ))
        } else if self.check_word("default") {
            self.bump();
            self.expect_word("conversion")?;
            Ok(Statement::CreateConversion(
                self.parse_create_conversion(start, true)?,
            ))
        } else if self.eat_word("conversion") {
            Ok(Statement::CreateConversion(
                self.parse_create_conversion(start, false)?,
            ))
        } else if self.eat_word("language") {
            Ok(Statement::CreateLanguage(
                self.parse_create_language(start, or_replace, false)?,
            ))
        } else if self.check_word("trusted") || self.check_word("procedural") {
            let trusted = self.eat_word("trusted");
            let _ = self.eat_word("procedural");
            self.expect_word("language")?;
            Ok(Statement::CreateLanguage(
                self.parse_create_language(start, or_replace, trusted)?,
            ))
        } else if self.eat_word("transform") {
            Ok(Statement::CreateTransform(
                self.parse_create_transform(start, or_replace)?,
            ))
        } else if self.eat_word("event") {
            self.expect_word("trigger")?;
            Ok(Statement::CreateEventTrigger(
                self.parse_create_event_trigger(start)?,
            ))
        } else {
            Err(self.syntax_error())
        }
    }

    fn parse_create_database(&mut self, start: usize) -> Result<CreateDatabaseStmt, ParseError> {
        let name = self.parse_word_ident()?;
        let _ = self.eat_keyword(Keyword::With);
        let mut options = Vec::new();
        while !self.at_end() {
            let option_start = self.peek().span.start;
            let mut option_name = self.parse_word_ident()?;
            if option_name.value == "connection" && self.check_word("limit") {
                let limit = self.parse_word_ident()?;
                option_name.value.push(' ');
                option_name.value.push_str(&limit.value);
            } else if option_name.value == "is" && self.check_word("template") {
                let template = self.parse_word_ident()?;
                option_name.value.push('_');
                option_name.value.push_str(&template.value);
            } else if option_name.value == "allow" && self.check_word("connections") {
                let connections = self.parse_word_ident()?;
                option_name.value.push('_');
                option_name.value.push_str(&connections.value);
            }
            let _ = self.eat_operator("=");
            let value = if self.at_end() {
                Expr {
                    kind: ExprKind::Default,
                    span: option_name.span,
                }
            } else {
                self.parse_loose_value()?
            };
            options.push(StorageParameter {
                name: option_name,
                value,
                span: self.span_from(option_start),
            });
        }
        Ok(CreateDatabaseStmt {
            name,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_create_tablespace(
        &mut self,
        start: usize,
    ) -> Result<CreateTablespaceStmt, ParseError> {
        let name = self.parse_word_ident()?;
        let owner = if self.eat_word("owner") {
            Some(self.parse_word_ident()?)
        } else {
            None
        };
        let location = if self.eat_word("location") {
            Some(self.parse_string()?)
        } else {
            None
        };
        let options = if self.eat_keyword(Keyword::With) {
            self.parse_storage_parameters()?
        } else {
            Vec::new()
        };
        Ok(CreateTablespaceStmt {
            name,
            owner,
            location,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_create_sequence(
        &mut self,
        start: usize,
        temporary: bool,
    ) -> Result<CreateSequenceStmt, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_object_name()?;
        let options = self.parse_sequence_options(false)?;
        Ok(CreateSequenceStmt {
            name,
            if_not_exists,
            temporary,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_alter_sequence(&mut self, start: usize) -> Result<AlterSequenceStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_keyword(Keyword::Sequence)?;
        let if_exists = self.parse_if_exists()?;
        let name = self.parse_object_name()?;
        let options = self.parse_sequence_options(true)?;
        Ok(AlterSequenceStmt {
            if_exists,
            name,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_sequence_options(
        &mut self,
        allow_restart: bool,
    ) -> Result<Vec<SequenceOption>, ParseError> {
        let mut options = Vec::new();
        loop {
            let start = self.peek().span.start;
            let kind = if self.eat_keyword(Keyword::As) {
                SequenceOptionKind::DataType(self.parse_simple_type_name()?)
            } else if self.eat_word("increment") {
                let _ = self.eat_keyword(Keyword::By);
                SequenceOptionKind::Increment(self.parse_other_operator()?)
            } else if self.eat_word("minvalue") {
                SequenceOptionKind::MinValue(Some(self.parse_other_operator()?))
            } else if self.eat_word("maxvalue") {
                SequenceOptionKind::MaxValue(Some(self.parse_other_operator()?))
            } else if self.eat_keyword(Keyword::No) {
                if self.eat_word("minvalue") {
                    SequenceOptionKind::MinValue(None)
                } else if self.eat_word("maxvalue") {
                    SequenceOptionKind::MaxValue(None)
                } else if self.eat_word("cycle") {
                    SequenceOptionKind::Cycle(false)
                } else {
                    return Err(self.syntax_error());
                }
            } else if self.eat_word("start") {
                let _ = self.eat_keyword(Keyword::With);
                SequenceOptionKind::Start(self.parse_other_operator()?)
            } else if self.eat_word("cache") {
                SequenceOptionKind::Cache(self.parse_other_operator()?)
            } else if self.eat_word("cycle") {
                SequenceOptionKind::Cycle(true)
            } else if self.eat_word("owned") {
                self.expect_keyword(Keyword::By)?;
                if self.eat_word("none") {
                    SequenceOptionKind::OwnedBy(None)
                } else {
                    SequenceOptionKind::OwnedBy(Some(self.parse_object_name()?))
                }
            } else if allow_restart && self.eat_word("restart") {
                let value = if self.eat_keyword(Keyword::With)
                    || matches!(
                        self.peek().kind,
                        TokenKind::Number(_) | TokenKind::Operator(_)
                    ) {
                    Some(self.parse_other_operator()?)
                } else {
                    None
                };
                SequenceOptionKind::Restart(value)
            } else {
                break;
            };
            options.push(SequenceOption {
                kind,
                span: self.span_from(start),
            });
        }
        Ok(options)
    }

    fn parse_create_view(
        &mut self,
        start: usize,
        temporary: bool,
        or_replace: bool,
    ) -> Result<CreateViewStmt, ParseError> {
        let _ = self.eat_keyword(Keyword::Recursive);
        let name = self.parse_object_name()?;
        let columns = if self.eat_punct(Punct::LeftParen) {
            let columns = self.parse_ident_list()?;
            self.expect_punct(Punct::RightParen)?;
            columns
        } else {
            Vec::new()
        };
        if self.check_keyword(Keyword::With)
            && matches!(self.token_at(1).kind, TokenKind::Punct(Punct::LeftParen))
        {
            self.bump();
            self.bump();
            let mut depth = 1usize;
            while depth > 0 && !matches!(self.peek().kind, TokenKind::Eof) {
                if self.eat_punct(Punct::LeftParen) {
                    depth += 1;
                } else if self.eat_punct(Punct::RightParen) {
                    depth -= 1;
                } else {
                    self.bump();
                }
            }
        }
        self.expect_keyword(Keyword::As)?;
        let query = Box::new(self.parse_select_stmt()?);
        let check_option = if self.eat_keyword(Keyword::With) {
            let option = if self.eat_word("cascaded") || self.eat_keyword(Keyword::Cascade) {
                CheckOption::Cascaded
            } else if self.eat_keyword(Keyword::Local) {
                CheckOption::Local
            } else {
                CheckOption::Cascaded
            };
            self.expect_keyword(Keyword::Check)?;
            self.expect_word("option")?;
            Some(option)
        } else {
            None
        };
        Ok(CreateViewStmt {
            or_replace,
            temporary,
            name,
            columns,
            query,
            check_option,
            span: self.span_from(start),
        })
    }

    fn parse_create_schema(&mut self, start: usize) -> Result<CreateSchemaStmt, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let mut name = None;
        if !self.check_word("authorization") && self.is_ident_like(0) {
            name = Some(self.parse_ident()?);
        }
        let authorization = if self.eat_word("authorization") {
            Some(self.parse_ident()?)
        } else {
            None
        };
        let mut elements = Vec::new();
        while !self.at_end() && !matches!(self.peek().kind, TokenKind::Eof) {
            elements.push(self.parse_statement()?);
        }
        Ok(CreateSchemaStmt {
            if_not_exists,
            name,
            authorization,
            elements,
            span: self.span_from(start),
        })
    }

    fn parse_create_role(&mut self, start: usize) -> Result<CreateRoleStmt, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_ident()?;
        let options = self.parse_role_options()?;
        Ok(CreateRoleStmt {
            if_not_exists,
            name,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_grant(&mut self, start: usize, revoke: bool) -> Result<GrantStmt, ParseError> {
        if revoke {
            self.expect_word("revoke")?;
        } else {
            self.expect_word("grant")?;
        }
        let mut grant_option = false;
        let mut admin_option = false;
        let mut inherit_option = None;
        let mut set_option = None;
        if revoke {
            loop {
                if self.check_word("grant") {
                    self.bump();
                    self.expect_word("option")?;
                    self.expect_keyword(Keyword::For)?;
                    grant_option = true;
                } else if self.check_word("admin") {
                    self.bump();
                    self.expect_word("option")?;
                    self.expect_keyword(Keyword::For)?;
                    admin_option = true;
                } else if self.check_word("inherit") {
                    self.bump();
                    self.expect_word("option")?;
                    self.expect_keyword(Keyword::For)?;
                    inherit_option = Some(false);
                } else if self.check_word("set") {
                    self.bump();
                    self.expect_word("option")?;
                    self.expect_keyword(Keyword::For)?;
                    set_option = Some(false);
                } else {
                    break;
                }
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        }

        let target = if self.grant_lists_privileges() {
            let mut privileges = Vec::new();
            loop {
                let name = self.parse_word_ident()?.value.to_ascii_uppercase();
                if name == "ALL" {
                    let _ = self.eat_word("privileges");
                }
                let columns = if self.check_punct(Punct::LeftParen) {
                    self.bump();
                    let columns = self.parse_ident_list()?;
                    self.expect_punct(Punct::RightParen)?;
                    columns
                } else {
                    Vec::new()
                };
                privileges.push(GrantPrivilege { name, columns });
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            self.expect_keyword(Keyword::On)?;
            let objects = self.parse_grant_objects()?;
            GrantTarget::Privileges {
                privileges,
                objects,
            }
        } else {
            GrantTarget::Roles(self.parse_role_spec_list()?)
        };

        if revoke {
            self.expect_keyword(Keyword::From)?;
        } else {
            self.expect_keyword(Keyword::To)?;
        }
        let grantees = self.parse_role_spec_list()?;

        let mut cascade = false;
        loop {
            if revoke && self.check_word("cascade") {
                self.bump();
                cascade = true;
            } else if revoke && self.check_word("restrict") {
                self.bump();
            } else if !revoke && self.check_word("with") {
                self.bump();
                if self.eat_word("grant") {
                    self.expect_word("option")?;
                    grant_option = true;
                } else if self.eat_word("admin") {
                    self.expect_word("option")?;
                    admin_option = true;
                } else if self.eat_word("inherit") {
                    inherit_option = Some(self.parse_bool_option()?);
                } else if self.eat_word("set") {
                    set_option = Some(self.parse_bool_option()?);
                } else {
                    return Err(self.syntax_error());
                }
            } else if self.check_word("granted") {
                self.bump();
                self.expect_keyword(Keyword::By)?;
                let _ = self.parse_role_spec()?;
            } else {
                break;
            }
        }

        Ok(GrantStmt {
            revoke,
            target,
            grantees,
            grant_option,
            admin_option,
            inherit_option,
            set_option,
            cascade,
            span: self.span_from(start),
        })
    }

    fn parse_alter_default_privileges(
        &mut self,
        start: usize,
    ) -> Result<AlterDefaultPrivilegesStmt, ParseError> {
        self.expect_word("alter")?;
        self.expect_word("default")?;
        self.expect_word("privileges")?;
        let mut for_roles = Vec::new();
        if self.eat_word("for") {
            if !self.eat_word("role") && !self.eat_word("user") {
                return Err(self.syntax_error());
            }
            for_roles = self.parse_role_spec_list()?;
        }
        let mut schemas = Vec::new();
        if self.eat_word("in") {
            self.expect_word("schema")?;
            schemas = self.parse_name_list()?;
        }
        let revoke = if self.eat_word("revoke") {
            true
        } else {
            self.expect_word("grant")?;
            false
        };
        let mut grant_option = false;
        if revoke && self.check_word("grant") && self.word_eq_at(1, "option") {
            self.bump();
            self.bump();
            self.expect_keyword(Keyword::For)?;
            grant_option = true;
        }
        let mut privileges = Vec::new();
        loop {
            let name = self.parse_word_ident()?.value.to_ascii_uppercase();
            if name == "ALL" {
                let _ = self.eat_word("privileges");
            }
            privileges.push(GrantPrivilege {
                name,
                columns: Vec::new(),
            });
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_keyword(Keyword::On)?;
        let object_type = if self.eat_word("tables") {
            DefaultPrivilegeObjectType::Tables
        } else if self.eat_word("sequences") {
            DefaultPrivilegeObjectType::Sequences
        } else if self.eat_word("functions") || self.eat_word("routines") {
            DefaultPrivilegeObjectType::Functions
        } else if self.eat_word("types") {
            DefaultPrivilegeObjectType::Types
        } else if self.eat_word("schemas") {
            DefaultPrivilegeObjectType::Schemas
        } else {
            return Err(self.syntax_error());
        };
        if revoke {
            self.expect_keyword(Keyword::From)?;
        } else {
            self.expect_keyword(Keyword::To)?;
        }
        let grantees = self.parse_role_spec_list()?;
        if revoke {
            // `CASCADE`/`RESTRICT` are accepted but not tracked: default
            // privileges affect future objects only.
            let _ = self.eat_word("cascade") || self.eat_word("restrict");
        } else if self.eat_word("with") {
            self.expect_word("grant")?;
            self.expect_word("option")?;
            grant_option = true;
        }
        Ok(AlterDefaultPrivilegesStmt {
            for_roles,
            schemas,
            revoke,
            grant_option,
            privileges,
            object_type,
            grantees,
            span: self.span_from(start),
        })
    }

    fn parse_bool_option(&mut self) -> Result<bool, ParseError> {
        if self.eat_word("true") {
            Ok(true)
        } else if self.eat_word("false") {
            Ok(false)
        } else {
            Err(self.syntax_error())
        }
    }

    /// Returns `true` when a `GRANT`/`REVOKE` names privileges rather than
    /// roles, decided by whether `ON` appears before `TO`/`FROM`.
    fn grant_lists_privileges(&self) -> bool {
        let mut offset = 0;
        loop {
            match &self.token_at(offset).kind {
                TokenKind::Eof | TokenKind::Punct(Punct::Semicolon) => return false,
                _ => {}
            }
            if let Some(word) = self.word_at(offset) {
                match word.as_str() {
                    "on" => return true,
                    "to" | "from" => return false,
                    _ => {}
                }
            }
            offset += 1;
        }
    }

    fn parse_grant_objects(&mut self) -> Result<GrantObjects, ParseError> {
        if self.eat_word("all") {
            if self.eat_word("tables") {
                self.expect_word("in")?;
                self.expect_word("schema")?;
                return Ok(GrantObjects::AllTablesInSchema(self.parse_name_list()?));
            }
            if self.eat_word("sequences") {
                self.expect_word("in")?;
                self.expect_word("schema")?;
                return Ok(GrantObjects::AllSequencesInSchema(self.parse_name_list()?));
            }
            if self.eat_word("functions")
                || self.eat_word("procedures")
                || self.eat_word("routines")
            {
                self.expect_word("in")?;
                self.expect_word("schema")?;
                return Ok(GrantObjects::AllFunctionsInSchema(self.parse_name_list()?));
            }
            return Err(self.syntax_error());
        }
        if self.eat_word("sequence") {
            return Ok(GrantObjects::Sequences(self.parse_name_list()?));
        }
        if self.eat_word("schema") {
            return Ok(GrantObjects::Schemas(self.parse_name_list()?));
        }
        if self.eat_word("database") {
            return Ok(GrantObjects::Databases(self.parse_name_list()?));
        }
        if self.check_word("function") || self.check_word("procedure") || self.check_word("routine")
        {
            self.bump();
            return Ok(GrantObjects::Functions(self.parse_grant_name_list()?));
        }
        if self.eat_word("type") || self.eat_word("domain") {
            return Ok(GrantObjects::Types(self.parse_name_list()?));
        }
        let _ = self.eat_word("table");
        Ok(GrantObjects::Tables(self.parse_grant_name_list()?))
    }

    /// Parses object names that may carry a function argument list, which is
    /// skipped.
    fn parse_grant_name_list(&mut self) -> Result<Vec<ObjectName>, ParseError> {
        let mut names = vec![self.parse_grant_object_name()?];
        while self.eat_punct(Punct::Comma) {
            names.push(self.parse_grant_object_name()?);
        }
        Ok(names)
    }

    fn parse_grant_object_name(&mut self) -> Result<ObjectName, ParseError> {
        let name = self.parse_object_name()?;
        if self.check_punct(Punct::LeftParen) {
            let mut depth = 0usize;
            loop {
                if self.check_punct(Punct::LeftParen) {
                    depth += 1;
                } else if self.check_punct(Punct::RightParen) {
                    depth -= 1;
                } else if matches!(self.peek().kind, TokenKind::Eof) {
                    return Err(self.syntax_error());
                }
                self.bump();
                if depth == 0 {
                    break;
                }
            }
        }
        Ok(name)
    }

    fn parse_role_spec_list(&mut self) -> Result<Vec<RoleSpec>, ParseError> {
        let mut roles = vec![self.parse_role_spec()?];
        while self.eat_punct(Punct::Comma) {
            roles.push(self.parse_role_spec()?);
        }
        Ok(roles)
    }

    fn parse_role_spec(&mut self) -> Result<RoleSpec, ParseError> {
        if self.eat_word("public") {
            return Ok(RoleSpec::Public);
        }
        if self.eat_word("current_user") || self.eat_word("current_role") {
            return Ok(RoleSpec::CurrentUser);
        }
        if self.eat_word("session_user") {
            return Ok(RoleSpec::SessionUser);
        }
        let _ = self.eat_word("group");
        Ok(RoleSpec::Name(self.parse_word_ident()?))
    }

    fn parse_role_options(&mut self) -> Result<Vec<RoleOption>, ParseError> {
        let mut options = Vec::new();
        let _ = self.eat_keyword(Keyword::With);
        loop {
            let option_start = self.peek().span.start;
            let (option_name, value) = if self.eat_word("login") {
                ("LOGIN".to_string(), None)
            } else if self.eat_word("nologin") {
                ("NOLOGIN".to_string(), None)
            } else if self.eat_word("superuser") {
                ("SUPERUSER".to_string(), None)
            } else if self.eat_word("nosuperuser") {
                ("NOSUPERUSER".to_string(), None)
            } else if self.eat_word("createdb") {
                ("CREATEDB".to_string(), None)
            } else if self.eat_word("nocreatedb") {
                ("NOCREATEDB".to_string(), None)
            } else if self.eat_word("createrole") {
                ("CREATEROLE".to_string(), None)
            } else if self.eat_word("nocreaterole") {
                ("NOCREATEROLE".to_string(), None)
            } else if self.eat_word("inherit") {
                ("INHERIT".to_string(), None)
            } else if self.eat_word("noinherit") {
                ("NOINHERIT".to_string(), None)
            } else if self.eat_word("replication") {
                ("REPLICATION".to_string(), None)
            } else if self.eat_word("noreplication") {
                ("NOREPLICATION".to_string(), None)
            } else if self.eat_word("bypassrls") {
                ("BYPASSRLS".to_string(), None)
            } else if self.eat_word("nobypassrls") {
                ("NOBYPASSRLS".to_string(), None)
            } else if self.eat_word("password") {
                ("PASSWORD".to_string(), self.parse_raw_option_value_simple())
            } else if self.eat_word("encrypted") {
                self.expect_word("password")?;
                ("PASSWORD".to_string(), self.parse_raw_option_value_simple())
            } else if self.eat_word("unencrypted") {
                self.expect_word("password")?;
                ("PASSWORD".to_string(), self.parse_raw_option_value_simple())
            } else if self.eat_word("in") {
                self.expect_word("role")?;
                ("IN ROLE".to_string(), Some(self.parse_role_name_list()?))
            } else if self.eat_word("role") {
                ("ROLE".to_string(), Some(self.parse_role_name_list()?))
            } else if self.eat_word("admin") {
                ("ADMIN".to_string(), Some(self.parse_role_name_list()?))
            } else if self.eat_word("user") {
                ("USER".to_string(), Some(self.parse_role_name_list()?))
            } else if self.eat_word("sysid") {
                ("SYSID".to_string(), self.parse_raw_option_value_simple())
            } else if self.eat_word("connection") {
                self.expect_word("limit")?;
                (
                    "CONNECTION LIMIT".to_string(),
                    self.parse_raw_option_value_simple(),
                )
            } else if self.eat_word("valid") {
                self.expect_word("until")?;
                (
                    "VALID UNTIL".to_string(),
                    self.parse_raw_option_value_simple(),
                )
            } else {
                break;
            };
            options.push(RoleOption {
                name: option_name,
                value,
                span: self.span_from(option_start),
            });
        }
        Ok(options)
    }

    fn parse_role_name_list(&mut self) -> Result<String, ParseError> {
        let mut names = vec![self.parse_word_ident()?.value];
        while self.eat_punct(Punct::Comma) {
            names.push(self.parse_word_ident()?.value);
        }
        Ok(names.join(", "))
    }

    fn parse_raw_option_value_simple(&mut self) -> Option<String> {
        let value = match &self.peek().kind {
            TokenKind::String(value) => value.clone(),
            TokenKind::Number(value) => value.clone(),
            TokenKind::Keyword(Keyword::Null) => "NULL".to_string(),
            TokenKind::Keyword(keyword) => keyword.as_str().to_ascii_lowercase(),
            TokenKind::Ident(value) => value.clone(),
            _ => return None,
        };
        self.bump();
        Some(value)
    }

    fn parse_create_extension(&mut self, start: usize) -> Result<CreateExtensionStmt, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_ident()?;
        let mut schema = None;
        let mut version = None;
        let mut cascade = false;
        let _ = self.eat_keyword(Keyword::With);
        loop {
            if self.eat_keyword(Keyword::Schema) {
                schema = Some(self.parse_ident()?);
            } else if self.eat_word("version") {
                version = Some(self.parse_version_value()?);
            } else if self.eat_keyword(Keyword::Cascade) {
                cascade = true;
            } else {
                break;
            }
        }
        Ok(CreateExtensionStmt {
            name,
            if_not_exists,
            schema,
            version,
            cascade,
            span: self.span_from(start),
        })
    }

    fn parse_version_value(&mut self) -> Result<String, ParseError> {
        let value = match &self.peek().kind {
            TokenKind::String(value)
            | TokenKind::Ident(value)
            | TokenKind::QuotedIdent(value)
            | TokenKind::Number(value) => value.clone(),
            TokenKind::Keyword(keyword) => keyword.as_str().to_ascii_lowercase(),
            _ => return Err(self.syntax_error()),
        };
        self.bump();
        Ok(value)
    }

    fn parse_alter_extension(&mut self, start: usize) -> Result<AlterExtensionStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_word("extension")?;
        let name = self.parse_ident()?;
        let action = if self.eat_keyword(Keyword::Update) {
            let version = if self.eat_keyword(Keyword::To) {
                Some(self.parse_version_value()?)
            } else {
                None
            };
            AlterExtensionAction::Update(version)
        } else if self.eat_keyword(Keyword::Set) {
            self.expect_keyword(Keyword::Schema)?;
            AlterExtensionAction::SetSchema(self.parse_ident()?)
        } else {
            return Err(self.syntax_error());
        };
        Ok(AlterExtensionStmt {
            name,
            action,
            span: self.span_from(start),
        })
    }

    fn parse_create_domain(&mut self, start: usize) -> Result<CreateDomainStmt, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_object_name()?;
        let _ = self.eat_keyword(Keyword::As);
        let type_name = self.parse_type_name()?;
        let mut collate = None;
        let mut default = None;
        let mut constraints = Vec::new();
        loop {
            if self.eat_keyword(Keyword::Collate) {
                collate = Some(self.parse_object_name()?);
            } else if self.eat_keyword(Keyword::Default) {
                default = Some(self.parse_expr()?);
            } else if self.starts_column_constraint() {
                constraints.push(self.parse_column_constraint()?);
            } else {
                break;
            }
        }
        Ok(CreateDomainStmt {
            if_not_exists,
            name,
            type_name,
            collate,
            default,
            constraints,
            span: self.span_from(start),
        })
    }

    fn parse_create_type(&mut self, start: usize) -> Result<CreateTypeStmt, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_object_name()?;
        let mut labels = Vec::new();
        let mut attributes = Vec::new();
        let mut options = Vec::new();
        let has_as = self.eat_keyword(Keyword::As);
        if has_as || self.check_punct(Punct::LeftParen) {
            if self.eat_word("enum") {
                self.expect_punct(Punct::LeftParen)?;
                loop {
                    labels.push(self.parse_string()?);
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
                self.expect_punct(Punct::RightParen)?;
            } else if self.eat_word("range") {
                if self.check_punct(Punct::LeftParen) {
                    options = self.parse_storage_parameters()?;
                }
            } else if self.check_punct(Punct::LeftParen) {
                if matches!(self.token_at(2).kind, TokenKind::Operator(ref op) if op == "=") {
                    options = self.parse_storage_parameters()?;
                } else {
                    self.expect_punct(Punct::LeftParen)?;
                    if !self.check_punct(Punct::RightParen) {
                        loop {
                            attributes.push(self.parse_column_def()?);
                            if !self.eat_punct(Punct::Comma) {
                                break;
                            }
                        }
                    }
                    self.expect_punct(Punct::RightParen)?;
                }
            }
        }
        Ok(CreateTypeStmt {
            if_not_exists,
            name,
            labels,
            attributes,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_create_function(
        &mut self,
        start: usize,
        or_replace: bool,
        is_procedure: bool,
    ) -> Result<CreateFunctionStmt, ParseError> {
        let name = self.parse_word_object_name()?;
        self.expect_punct(Punct::LeftParen)?;
        let mut args = Vec::new();
        if !self.check_punct(Punct::RightParen) {
            loop {
                args.push(self.parse_function_parameter()?);
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        }
        self.expect_punct(Punct::RightParen)?;
        let mut returns = None;
        let mut returns_set = false;
        let mut returns_table = Vec::new();
        if self.eat_word("returns") {
            if self.eat_word("table") {
                self.expect_punct(Punct::LeftParen)?;
                if !self.check_punct(Punct::RightParen) {
                    loop {
                        returns_table.push(self.parse_column_def()?);
                        if !self.eat_punct(Punct::Comma) {
                            break;
                        }
                    }
                }
                self.expect_punct(Punct::RightParen)?;
            } else {
                if self.eat_word("setof") {
                    returns_set = true;
                }
                returns = Some(self.parse_type_name_with_stop(is_function_option_word)?);
            }
        }
        let mut language = None;
        let mut body = None;
        let mut options = Vec::new();
        loop {
            let option_start = self.peek().span.start;
            if self.eat_word("language") {
                language = Some(match self.peek().kind.clone() {
                    TokenKind::String(value) => {
                        self.bump();
                        Ident {
                            value,
                            quoted: false,
                            span: self.span_from(option_start),
                        }
                    }
                    _ => self.parse_word_ident()?,
                });
            } else if self.eat_keyword(Keyword::As) {
                body = Some(self.parse_string()?);
                if self.eat_punct(Punct::Comma) {
                    let second = self.parse_string()?;
                    options.push(FunctionOption {
                        name: "AS".to_string(),
                        value: Some(second),
                        span: self.span_from(option_start),
                    });
                }
            } else if self.check_keyword(Keyword::Set)
                && !matches!(self.token_at(1).kind, TokenKind::Punct(Punct::LeftParen))
            {
                let value_start = self.token_at(1).span.start;
                self.bump();
                let _ = self.parse_setting_name()?;
                if !self.eat_keyword(Keyword::To) && !self.eat_operator("=") {
                    return Err(self.syntax_error());
                }
                let _ = self.parse_set_value_body()?;
                let value = self
                    .source
                    .get(value_start..self.prev_end)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                options.push(FunctionOption {
                    name: "SET".to_string(),
                    value: Some(value),
                    span: self.span_from(option_start),
                });
            } else if self.check_word("begin") && self.word_eq_at(1, "atomic") {
                self.bump();
                self.bump();
                loop {
                    if self.check_keyword(Keyword::End) {
                        break;
                    }
                    if self.eat_punct(Punct::Semicolon) {
                        continue;
                    }
                    self.parse_statement()?;
                    let _ = self.eat_punct(Punct::Semicolon);
                }
                let end = self.expect_keyword(Keyword::End)?;
                body = Some(
                    self.source
                        .get(option_start..end.span.end)
                        .unwrap_or_default()
                        .to_string(),
                );
                options.push(FunctionOption {
                    name: "BEGIN ATOMIC".to_string(),
                    value: None,
                    span: self.span_from(option_start),
                });
            } else if self.eat_word("returns") {
                self.expect_keyword(Keyword::Null)?;
                self.expect_keyword(Keyword::On)?;
                self.expect_keyword(Keyword::Null)?;
                self.expect_word("input")?;
                options.push(FunctionOption {
                    name: "RETURNS NULL ON NULL INPUT".to_string(),
                    value: None,
                    span: self.span_from(option_start),
                });
            } else if self.eat_word("immutable") {
                options.push(FunctionOption {
                    name: "IMMUTABLE".to_string(),
                    value: None,
                    span: self.span_from(option_start),
                });
            } else if self.eat_word("stable") {
                options.push(FunctionOption {
                    name: "STABLE".to_string(),
                    value: None,
                    span: self.span_from(option_start),
                });
            } else if self.eat_word("volatile") {
                options.push(FunctionOption {
                    name: "VOLATILE".to_string(),
                    value: None,
                    span: self.span_from(option_start),
                });
            } else if self.eat_word("strict") {
                options.push(FunctionOption {
                    name: "STRICT".to_string(),
                    value: None,
                    span: self.span_from(option_start),
                });
            } else if self.eat_word("leakproof") {
                options.push(FunctionOption {
                    name: "LEAKPROOF".to_string(),
                    value: None,
                    span: self.span_from(option_start),
                });
            } else if self.eat_word("security") {
                let value = if self.eat_word("definer") {
                    "DEFINER"
                } else {
                    self.expect_word("invoker")?;
                    "INVOKER"
                };
                options.push(FunctionOption {
                    name: "SECURITY".to_string(),
                    value: Some(value.to_string()),
                    span: self.span_from(option_start),
                });
            } else if self.eat_word("cost") {
                options.push(FunctionOption {
                    name: "COST".to_string(),
                    value: self.parse_raw_option_value_simple(),
                    span: self.span_from(option_start),
                });
            } else if self.eat_word("rows") {
                options.push(FunctionOption {
                    name: "ROWS".to_string(),
                    value: self.parse_raw_option_value_simple(),
                    span: self.span_from(option_start),
                });
            } else if self.eat_word("return") {
                let value = self.parse_expr()?;
                options.push(FunctionOption {
                    name: "RETURN".to_string(),
                    value: Some(format!("{value:?}")),
                    span: self.span_from(option_start),
                });
            } else if self.eat_word("parallel") {
                options.push(FunctionOption {
                    name: "PARALLEL".to_string(),
                    value: self.parse_raw_option_value_simple(),
                    span: self.span_from(option_start),
                });
            } else if self.eat_word("window") {
                options.push(FunctionOption {
                    name: "WINDOW".to_string(),
                    value: None,
                    span: self.span_from(option_start),
                });
            } else if self.eat_word("called") {
                self.expect_keyword(Keyword::On)?;
                let _ = self.eat_keyword(Keyword::Null);
                let _ = self.eat_word("input");
                options.push(FunctionOption {
                    name: "CALLED ON NULL INPUT".to_string(),
                    value: None,
                    span: self.span_from(option_start),
                });
            } else {
                break;
            }
        }
        Ok(CreateFunctionStmt {
            or_replace,
            is_procedure,
            name,
            args,
            returns,
            returns_set,
            returns_table,
            language,
            body,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_function_parameter(&mut self) -> Result<FunctionParameter, ParseError> {
        let start = self.peek().span.start;
        let parse_mode = |parser: &mut Self| -> Option<FunctionParamMode> {
            if parser.eat_word("inout") {
                Some(FunctionParamMode::InOut)
            } else if parser.eat_word("in") {
                Some(FunctionParamMode::In)
            } else if parser.eat_word("out") {
                Some(FunctionParamMode::Out)
            } else if parser.eat_word("variadic") {
                Some(FunctionParamMode::Variadic)
            } else {
                None
            }
        };
        let first_word_is_mode = matches!(
            self.peek_word().as_deref(),
            Some("in" | "out" | "inout" | "variadic")
        );
        let mut mode = if first_word_is_mode {
            parse_mode(self).unwrap_or(FunctionParamMode::In)
        } else {
            FunctionParamMode::In
        };
        let next_is_mode = matches!(
            self.word_at(1).as_deref(),
            Some("in" | "out" | "inout" | "variadic")
        );
        let next_starts_type = self.is_ident_like(1)
            || matches!(
                self.token_at(1).kind,
                TokenKind::Keyword(
                    Keyword::Json
                        | Keyword::With
                        | Keyword::Without
                        | Keyword::Zone
                        | Keyword::To
                        | Keyword::Array
                )
            );
        let name = if self.is_ident_like(0)
            && (next_starts_type || next_is_mode)
            && !self.multiword_type_start()
        {
            let name = Some(self.parse_ident()?);
            if next_is_mode {
                if let Some(parsed) = parse_mode(self) {
                    mode = parsed;
                }
            }
            name
        } else {
            None
        };
        let type_name = self.parse_type_name()?;
        let default = if self.eat_keyword(Keyword::Default) || self.eat_operator("=") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(FunctionParameter {
            mode,
            name,
            type_name,
            default,
            span: self.span_from(start),
        })
    }

    fn multiword_type_start(&self) -> bool {
        matches!(
            self.peek_word().as_deref(),
            Some("double" | "character" | "timestamp" | "time" | "bit" | "national" | "interval")
        )
    }

    fn parse_trigger_target(&mut self) -> Result<TriggerTarget, ParseError> {
        if self.eat_word("all") {
            Ok(TriggerTarget::All)
        } else if self.eat_word("user") {
            Ok(TriggerTarget::User)
        } else {
            Ok(TriggerTarget::Name(self.parse_name_ident()?))
        }
    }

    fn parse_create_trigger(&mut self, start: usize) -> Result<CreateTriggerStmt, ParseError> {
        let name = self.parse_ident()?;
        let timing = if self.eat_word("before") {
            TriggerTiming::Before
        } else if self.eat_word("after") {
            TriggerTiming::After
        } else if self.eat_word("instead") {
            self.expect_word("of")?;
            TriggerTiming::InsteadOf
        } else {
            return Err(self.syntax_error());
        };
        let mut events = Vec::new();
        loop {
            let event_start = self.peek().span.start;
            let kind = if self.eat_keyword(Keyword::Insert) {
                TriggerEventKind::Insert
            } else if self.eat_keyword(Keyword::Update) {
                let columns = if self.eat_keyword(Keyword::Of) {
                    self.parse_ident_list()?
                } else {
                    Vec::new()
                };
                TriggerEventKind::Update(columns)
            } else if self.eat_keyword(Keyword::Delete) {
                TriggerEventKind::Delete
            } else if self.eat_word("truncate") {
                TriggerEventKind::Truncate
            } else {
                return Err(self.syntax_error());
            };
            events.push(TriggerEvent {
                kind,
                span: self.span_from(event_start),
            });
            if !self.eat_keyword(Keyword::Or) {
                break;
            }
        }
        self.expect_keyword(Keyword::On)?;
        let table = self.parse_object_name()?;
        let for_each_row = if self.eat_keyword(Keyword::For) {
            let _ = self.eat_word("each");
            if self.eat_keyword(Keyword::Row) {
                true
            } else {
                self.expect_word("statement")?;
                false
            }
        } else {
            false
        };
        let when = if self.eat_keyword(Keyword::When) {
            self.expect_punct(Punct::LeftParen)?;
            let expr = self.parse_expr()?;
            self.expect_punct(Punct::RightParen)?;
            Some(expr)
        } else {
            None
        };
        self.expect_keyword(Keyword::Execute)?;
        if !self.eat_keyword(Keyword::Function) {
            self.expect_word("procedure")?;
        }
        let function = self.parse_object_name()?;
        let mut args = Vec::new();
        if self.eat_punct(Punct::LeftParen) {
            if !self.check_punct(Punct::RightParen) {
                loop {
                    args.push(self.parse_trigger_func_arg()?);
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightParen)?;
        }
        Ok(CreateTriggerStmt {
            name,
            timing,
            events,
            table,
            for_each_row,
            when,
            function,
            args,
            span: self.span_from(start),
        })
    }

    fn parse_create_publication(
        &mut self,
        start: usize,
    ) -> Result<CreatePublicationStmt, ParseError> {
        let name = self.parse_ident()?;
        let target = if self.eat_keyword(Keyword::For) {
            if self.eat_keyword(Keyword::All) {
                self.expect_keyword(Keyword::Tables)?;
                Some(PublicationTarget::AllTables)
            } else if self.eat_keyword(Keyword::Table) {
                Some(PublicationTarget::Tables(self.parse_name_list()?))
            } else {
                self.expect_keyword(Keyword::Tables)?;
                self.expect_keyword(Keyword::In)?;
                self.expect_keyword(Keyword::Schema)?;
                Some(PublicationTarget::TablesInSchema(self.parse_name_list()?))
            }
        } else {
            None
        };
        let options = if self.eat_keyword(Keyword::With) {
            self.parse_raw_options()?
        } else {
            Vec::new()
        };
        Ok(CreatePublicationStmt {
            name,
            target,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_create_subscription(
        &mut self,
        start: usize,
    ) -> Result<CreateSubscriptionStmt, ParseError> {
        let name = self.parse_ident()?;
        self.expect_word("connection")?;
        let connection = self.parse_string()?;
        self.expect_word("publication")?;
        let publications = self.parse_publication_list()?;
        let options = if self.eat_keyword(Keyword::With) {
            self.parse_raw_options()?
        } else {
            Vec::new()
        };
        Ok(CreateSubscriptionStmt {
            name,
            connection,
            publications,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_create_aggregate(&mut self, start: usize) -> Result<CreateAggregateStmt, ParseError> {
        let name = self.parse_object_name()?;
        self.expect_punct(Punct::LeftParen)?;
        let mut ordered_set = false;
        let (args, options, legacy) = if self.check_operator("*") {
            self.bump();
            self.expect_punct(Punct::RightParen)?;
            (Vec::new(), self.parse_raw_options()?, false)
        } else if self.aggregate_has_options() {
            (Vec::new(), self.parse_raw_options_body()?, true)
        } else {
            let mut args = Vec::new();
            if !self.check_punct(Punct::RightParen) {
                loop {
                    args.push(self.parse_type_name()?);
                    if self.eat_keyword(Keyword::Order) {
                        self.expect_keyword(Keyword::By)?;
                        ordered_set = true;
                        continue;
                    }
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightParen)?;
            (args, self.parse_raw_options()?, false)
        };
        Ok(CreateAggregateStmt {
            name,
            args,
            ordered_set,
            options,
            legacy,
            span: self.span_from(start),
        })
    }

    fn aggregate_has_options(&self) -> bool {
        let mut depth = 0usize;
        let mut offset = 0usize;
        loop {
            let token = self.token_at(offset);
            match &token.kind {
                TokenKind::Eof => return false,
                TokenKind::Punct(Punct::LeftParen) => depth += 1,
                TokenKind::Punct(Punct::RightParen) => {
                    if depth == 0 {
                        return false;
                    }
                    depth -= 1;
                }
                TokenKind::Operator(op) if op == "=" && depth == 0 => return true,
                _ => {}
            }
            offset += 1;
        }
    }

    fn parse_create_text_search(
        &mut self,
        start: usize,
    ) -> Result<CreateTextSearchStmt, ParseError> {
        let kind = self.parse_text_search_kind()?;
        let name = self.parse_object_name()?;
        let options = self.parse_raw_options()?;
        Ok(CreateTextSearchStmt {
            kind,
            name,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_text_search_kind(&mut self) -> Result<TextSearchKind, ParseError> {
        if self.eat_word("configuration") {
            Ok(TextSearchKind::Configuration)
        } else if self.eat_word("dictionary") {
            Ok(TextSearchKind::Dictionary)
        } else if self.eat_word("parser") {
            Ok(TextSearchKind::Parser)
        } else if self.eat_word("template") {
            Ok(TextSearchKind::Template)
        } else {
            Err(self.syntax_error())
        }
    }

    fn parse_create_statistics(
        &mut self,
        start: usize,
    ) -> Result<CreateStatisticsStmt, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = if self.check_keyword(Keyword::On) || self.check_punct(Punct::LeftParen) {
            None
        } else {
            Some(self.parse_object_name()?)
        };
        let kinds = if self.eat_punct(Punct::LeftParen) {
            let kinds = self.parse_ident_list()?;
            self.expect_punct(Punct::RightParen)?;
            kinds
        } else {
            Vec::new()
        };
        self.expect_keyword(Keyword::On)?;
        let columns = self.parse_expr_list()?;
        self.expect_keyword(Keyword::From)?;
        let table = self.parse_object_name()?;
        Ok(CreateStatisticsStmt {
            name,
            if_not_exists,
            kinds,
            columns,
            table,
            span: self.span_from(start),
        })
    }

    fn parse_create_cast(&mut self, start: usize) -> Result<CreateCastStmt, ParseError> {
        self.expect_punct(Punct::LeftParen)?;
        let source = self.parse_type_name()?;
        self.expect_keyword(Keyword::As)?;
        let target = self.parse_type_name()?;
        self.expect_punct(Punct::RightParen)?;
        let method = if self.eat_keyword(Keyword::With) {
            if self.eat_keyword(Keyword::Function) {
                let name = self.parse_object_name()?;
                let args = if self.check_punct(Punct::LeftParen) {
                    Some(self.parse_type_list()?)
                } else {
                    None
                };
                CastMethod::Function { name, args }
            } else {
                self.expect_word("inout")?;
                CastMethod::WithInout
            }
        } else {
            self.expect_keyword(Keyword::Without)?;
            self.expect_keyword(Keyword::Function)?;
            CastMethod::WithoutFunction
        };
        let context = if self.eat_keyword(Keyword::As) {
            if self.eat_word("assignment") {
                Some(CastContext::Assignment)
            } else {
                self.expect_word("implicit")?;
                Some(CastContext::Implicit)
            }
        } else {
            None
        };
        Ok(CreateCastStmt {
            source,
            target,
            method,
            context,
            span: self.span_from(start),
        })
    }

    fn parse_type_list(&mut self) -> Result<Vec<TypeName>, ParseError> {
        self.expect_punct(Punct::LeftParen)?;
        let mut types = Vec::new();
        if !self.check_punct(Punct::RightParen) {
            loop {
                types.push(self.parse_type_name()?);
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        }
        self.expect_punct(Punct::RightParen)?;
        Ok(types)
    }

    fn parse_create_operator(&mut self, start: usize) -> Result<CreateOperatorStmt, ParseError> {
        let name = self.parse_operator_name()?;
        let options = self.parse_raw_options()?;
        Ok(CreateOperatorStmt {
            name,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_create_operator_family(
        &mut self,
        start: usize,
    ) -> Result<CreateOperatorFamilyStmt, ParseError> {
        let name = self.parse_object_name()?;
        self.expect_keyword(Keyword::Using)?;
        let method = self.parse_ident()?;
        Ok(CreateOperatorFamilyStmt {
            name,
            method,
            span: self.span_from(start),
        })
    }

    fn parse_create_operator_class(
        &mut self,
        start: usize,
    ) -> Result<CreateOperatorClassStmt, ParseError> {
        let name = self.parse_object_name()?;
        let default = self.eat_keyword(Keyword::Default);
        self.expect_keyword(Keyword::For)?;
        self.expect_keyword(Keyword::Type)?;
        let type_name = self.parse_type_name()?;
        self.expect_keyword(Keyword::Using)?;
        let method = self.parse_ident()?;
        let family = if self.eat_word("family") {
            Some(self.parse_object_name()?)
        } else {
            None
        };
        self.expect_keyword(Keyword::As)?;
        let mut items = Vec::new();
        loop {
            let item = if self.eat_word("storage") {
                OperatorClassItem::Storage(self.parse_type_name()?)
            } else if self.eat_keyword(Keyword::Operator) {
                let number = self.parse_number_expr()?;
                let name = self.parse_operator_name()?;
                let (left, right) = if self.check_punct(Punct::LeftParen) {
                    let mut types = self.parse_type_list()?.into_iter();
                    (types.next(), types.next())
                } else {
                    (None, None)
                };
                let purpose = if self.eat_keyword(Keyword::For) {
                    if self.eat_word("search") {
                        Some(OperatorPurpose::Search)
                    } else {
                        self.expect_keyword(Keyword::Order)?;
                        self.expect_keyword(Keyword::By)?;
                        Some(OperatorPurpose::OrderBy(self.parse_object_name()?))
                    }
                } else {
                    None
                };
                OperatorClassItem::Operator {
                    number,
                    name,
                    left,
                    right,
                    purpose,
                }
            } else if self.eat_keyword(Keyword::Function) {
                let number = self.parse_number_expr()?;
                let args = if self.check_punct(Punct::LeftParen) {
                    self.parse_type_list()?
                } else {
                    Vec::new()
                };
                let name = self.parse_object_name()?;
                OperatorClassItem::Function { number, args, name }
            } else {
                return Err(self.syntax_error());
            };
            items.push(item);
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        Ok(CreateOperatorClassStmt {
            name,
            default,
            type_name,
            method,
            family,
            items,
            span: self.span_from(start),
        })
    }

    fn parse_create_policy(&mut self, start: usize) -> Result<CreatePolicyStmt, ParseError> {
        let name = self.parse_ident()?;
        self.expect_keyword(Keyword::On)?;
        let table = self.parse_object_name()?;
        let permissive = if self.eat_keyword(Keyword::As) {
            if self.eat_word("permissive") {
                Some(true)
            } else {
                self.expect_word("restrictive")?;
                Some(false)
            }
        } else {
            None
        };
        let command = if self.eat_keyword(Keyword::For) {
            Some(if self.eat_keyword(Keyword::All) {
                PolicyCommand::All
            } else if self.eat_keyword(Keyword::Select) {
                PolicyCommand::Select
            } else if self.eat_keyword(Keyword::Insert) {
                PolicyCommand::Insert
            } else if self.eat_keyword(Keyword::Update) {
                PolicyCommand::Update
            } else if self.eat_keyword(Keyword::Delete) {
                PolicyCommand::Delete
            } else {
                return Err(self.syntax_error());
            })
        } else {
            None
        };
        let roles = if self.eat_keyword(Keyword::To) {
            self.parse_ident_list()?
        } else {
            Vec::new()
        };
        let using = if self.eat_keyword(Keyword::Using) {
            self.expect_punct(Punct::LeftParen)?;
            let expr = self.parse_expr()?;
            self.expect_punct(Punct::RightParen)?;
            Some(expr)
        } else {
            None
        };
        let with_check = if self.eat_keyword(Keyword::With) {
            self.expect_keyword(Keyword::Check)?;
            self.expect_punct(Punct::LeftParen)?;
            let expr = self.parse_expr()?;
            self.expect_punct(Punct::RightParen)?;
            Some(expr)
        } else {
            None
        };
        Ok(CreatePolicyStmt {
            name,
            table,
            permissive,
            command,
            roles,
            using,
            with_check,
            span: self.span_from(start),
        })
    }

    fn parse_create_foreign_data_wrapper(
        &mut self,
        start: usize,
    ) -> Result<CreateForeignDataWrapperStmt, ParseError> {
        let name = self.parse_word_ident()?;
        let mut handler = None;
        let mut validator = None;
        let mut options = Vec::new();
        loop {
            if self.eat_word("handler") {
                handler = Some(self.parse_word_object_name()?);
            } else if self.eat_word("validator") {
                validator = Some(self.parse_word_object_name()?);
            } else if self.eat_word("no") {
                if self.eat_word("handler") {
                    handler = None;
                } else {
                    self.expect_word("validator")?;
                    validator = None;
                }
            } else if self.eat_word("options") {
                options = self.parse_storage_parameters()?;
            } else {
                break;
            }
        }
        Ok(CreateForeignDataWrapperStmt {
            name,
            handler,
            validator,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_create_foreign_table(
        &mut self,
        start: usize,
    ) -> Result<CreateForeignTableStmt, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_object_name()?;
        self.expect_punct(Punct::LeftParen)?;
        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        let mut like = Vec::new();
        if !self.check_punct(Punct::RightParen) {
            loop {
                if self.eat_keyword(Keyword::Like) {
                    let like_start = self.peek().span.start;
                    let source = self.parse_object_name()?;
                    let mut options = Vec::new();
                    while self.check_word("including") || self.check_word("excluding") {
                        let prefix = self.parse_word_ident()?.value.to_ascii_uppercase();
                        let option = self.parse_word_ident()?.value.to_ascii_uppercase();
                        options.push(format!("{prefix} {option}"));
                    }
                    like.push(TableLikeClause {
                        source,
                        options,
                        span: self.span_from(like_start),
                    });
                } else if self.starts_table_constraint() {
                    constraints.push(self.parse_table_constraint()?);
                } else {
                    columns.push(self.parse_column_def()?);
                }
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        }
        self.expect_punct(Punct::RightParen)?;
        self.expect_word("server")?;
        let server = self.parse_ident()?;
        let options = if self.eat_word("options") {
            self.parse_raw_options()?
        } else {
            Vec::new()
        };
        Ok(CreateForeignTableStmt {
            name,
            if_not_exists,
            columns,
            constraints,
            like,
            server,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_create_server(&mut self, start: usize) -> Result<CreateServerStmt, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_ident()?;
        let mut server_type = None;
        let mut version = None;
        let mut foreign_data_wrapper = None;
        let mut options = Vec::new();
        loop {
            if self.eat_keyword(Keyword::Type) {
                server_type = Some(self.parse_version_value()?);
            } else if self.eat_word("version") {
                version = Some(self.parse_version_value()?);
            } else if self.eat_word("foreign") {
                self.expect_word("data")?;
                self.expect_word("wrapper")?;
                foreign_data_wrapper = Some(self.parse_object_name()?);
            } else if self.eat_word("options") {
                options = self.parse_raw_options()?;
            } else {
                break;
            }
        }
        Ok(CreateServerStmt {
            name,
            if_not_exists,
            server_type,
            version,
            foreign_data_wrapper,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_create_user_mapping(
        &mut self,
        start: usize,
    ) -> Result<CreateUserMappingStmt, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        self.expect_keyword(Keyword::For)?;
        let user = self.parse_word_ident()?;
        self.expect_word("server")?;
        let server = self.parse_word_ident()?;
        let options = if self.eat_word("options") {
            self.parse_raw_options()?
        } else {
            Vec::new()
        };
        Ok(CreateUserMappingStmt {
            if_not_exists,
            user,
            server,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_create_access_method(
        &mut self,
        start: usize,
    ) -> Result<CreateAccessMethodStmt, ParseError> {
        let name = self.parse_ident()?;
        self.expect_keyword(Keyword::Type)?;
        let method_type = if self.eat_keyword(Keyword::Index) {
            AccessMethodType::Index
        } else {
            self.expect_keyword(Keyword::Table)?;
            AccessMethodType::Table
        };
        self.expect_word("handler")?;
        let handler = self.parse_object_name()?;
        Ok(CreateAccessMethodStmt {
            name,
            method_type,
            handler,
            span: self.span_from(start),
        })
    }

    fn parse_create_collation(&mut self, start: usize) -> Result<CreateCollationStmt, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_object_name()?;
        let from = if self.eat_keyword(Keyword::From) {
            Some(self.parse_object_name()?)
        } else {
            None
        };
        let options = if self.check_punct(Punct::LeftParen) {
            self.parse_raw_options()?
        } else {
            Vec::new()
        };
        Ok(CreateCollationStmt {
            name,
            if_not_exists,
            from,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_create_conversion(
        &mut self,
        start: usize,
        default: bool,
    ) -> Result<CreateConversionStmt, ParseError> {
        let name = self.parse_object_name()?;
        self.expect_keyword(Keyword::For)?;
        let for_encoding = self.parse_version_value()?;
        self.expect_keyword(Keyword::To)?;
        let to_encoding = self.parse_version_value()?;
        self.expect_keyword(Keyword::From)?;
        let function = self.parse_object_name()?;
        Ok(CreateConversionStmt {
            name,
            default,
            for_encoding,
            to_encoding,
            function,
            span: self.span_from(start),
        })
    }

    fn parse_create_language(
        &mut self,
        start: usize,
        or_replace: bool,
        trusted: bool,
    ) -> Result<CreateLanguageStmt, ParseError> {
        let name = self.parse_ident()?;
        let mut handler = None;
        let mut inline = None;
        let mut validator = None;
        loop {
            if self.eat_word("handler") {
                handler = Some(self.parse_object_name()?);
            } else if self.eat_word("inline") {
                inline = Some(self.parse_object_name()?);
            } else if self.eat_word("validator") {
                validator = Some(self.parse_object_name()?);
            } else {
                break;
            }
        }
        Ok(CreateLanguageStmt {
            name,
            or_replace,
            trusted,
            handler,
            inline,
            validator,
            span: self.span_from(start),
        })
    }

    fn parse_create_transform(
        &mut self,
        start: usize,
        or_replace: bool,
    ) -> Result<CreateTransformStmt, ParseError> {
        self.expect_keyword(Keyword::For)?;
        let type_name = self.parse_type_name_with_stop(|word| word == "language")?;
        self.expect_word("language")?;
        let language = self.parse_ident()?;
        self.expect_punct(Punct::LeftParen)?;
        let mut from_sql = None;
        let mut to_sql = None;
        loop {
            let function_start = self.peek().span.start;
            let target = if self.eat_keyword(Keyword::From) {
                true
            } else if self.eat_keyword(Keyword::To) {
                false
            } else {
                return Err(self.syntax_error());
            };
            self.expect_word("sql")?;
            self.expect_keyword(Keyword::With)?;
            self.expect_keyword(Keyword::Function)?;
            let function = self.parse_object_name()?;
            let args = if self.check_punct(Punct::LeftParen) {
                self.parse_type_list()?
            } else {
                Vec::new()
            };
            let transform = TransformFunction {
                function,
                args,
                span: self.span_from(function_start),
            };
            if target {
                from_sql = Some(transform);
            } else {
                to_sql = Some(transform);
            }
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_punct(Punct::RightParen)?;
        Ok(CreateTransformStmt {
            or_replace,
            type_name,
            language,
            from_sql,
            to_sql,
            span: self.span_from(start),
        })
    }

    fn parse_create_event_trigger(
        &mut self,
        start: usize,
    ) -> Result<CreateEventTriggerStmt, ParseError> {
        let name = self.parse_ident()?;
        self.expect_keyword(Keyword::On)?;
        let event = self.parse_word_ident()?;
        let mut when_tags = Vec::new();
        if self.eat_keyword(Keyword::When) {
            self.expect_word("tag")?;
            self.expect_keyword(Keyword::In)?;
            self.expect_punct(Punct::LeftParen)?;
            loop {
                when_tags.push(self.parse_string()?);
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            self.expect_punct(Punct::RightParen)?;
        }
        self.expect_keyword(Keyword::Execute)?;
        if !self.eat_keyword(Keyword::Function) {
            self.expect_word("procedure")?;
        }
        let function = self.parse_object_name()?;
        if self.eat_punct(Punct::LeftParen) {
            self.expect_punct(Punct::RightParen)?;
        }
        Ok(CreateEventTriggerStmt {
            name,
            event,
            when_tags,
            function,
            span: self.span_from(start),
        })
    }

    fn parse_alter_server(&mut self, start: usize) -> Result<AlterServerStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_word("server")?;
        let name = self.parse_ident()?;
        let version = if self.eat_word("version") {
            Some(self.parse_version_value()?)
        } else {
            None
        };
        let options = if self.check_word("options") {
            self.parse_alter_options()?
        } else {
            Vec::new()
        };
        Ok(AlterServerStmt {
            name,
            version,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_alter_user_mapping(
        &mut self,
        start: usize,
    ) -> Result<AlterUserMappingStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_word("user")?;
        self.expect_word("mapping")?;
        self.expect_keyword(Keyword::For)?;
        let user = self.parse_word_ident()?;
        self.expect_word("server")?;
        let server = self.parse_word_ident()?;
        let options = self.parse_alter_options()?;
        Ok(AlterUserMappingStmt {
            user,
            server,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_alter_event_trigger(
        &mut self,
        start: usize,
    ) -> Result<AlterEventTriggerStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_word("event")?;
        self.expect_word("trigger")?;
        let name = self.parse_ident()?;
        let action = if self.eat_word("enable") {
            if self.eat_word("replica") {
                AlterEventTriggerAction::EnableReplica
            } else if self.eat_word("always") {
                AlterEventTriggerAction::EnableAlways
            } else {
                AlterEventTriggerAction::Enable
            }
        } else if self.eat_word("disable") {
            AlterEventTriggerAction::Disable
        } else if self.eat_keyword(Keyword::Rename) {
            self.expect_keyword(Keyword::To)?;
            AlterEventTriggerAction::RenameTo(self.parse_ident()?)
        } else if self.eat_word("owner") {
            self.expect_keyword(Keyword::To)?;
            AlterEventTriggerAction::OwnerTo(self.parse_ident()?)
        } else {
            return Err(self.syntax_error());
        };
        Ok(AlterEventTriggerStmt {
            name,
            action,
            span: self.span_from(start),
        })
    }

    fn parse_alter_system(&mut self, start: usize) -> Result<AlterSystemStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_word("system")?;
        let action = if self.eat_keyword(Keyword::Reset) {
            if self.eat_keyword(Keyword::All) {
                AlterSystemAction::ResetAll
            } else {
                AlterSystemAction::Reset(self.parse_setting_name()?)
            }
        } else if self.eat_keyword(Keyword::Set) {
            let name = self.parse_setting_name()?;
            if !self.eat_keyword(Keyword::To) && !self.eat_operator("=") {
                return Err(self.syntax_error());
            }
            AlterSystemAction::Set {
                name,
                value: self.parse_set_value_body()?,
            }
        } else {
            return Err(self.syntax_error());
        };
        Ok(AlterSystemStmt {
            action,
            span: self.span_from(start),
        })
    }

    fn parse_alter_options(&mut self) -> Result<Vec<AlterOption>, ParseError> {
        self.expect_word("options")?;
        self.expect_punct(Punct::LeftParen)?;
        let mut options = Vec::new();
        if !self.check_punct(Punct::RightParen) {
            loop {
                let option_start = self.peek().span.start;
                let action = if self.eat_keyword(Keyword::Add) {
                    Some(AlterOptionAction::Add)
                } else if self.eat_keyword(Keyword::Set) {
                    Some(AlterOptionAction::Set)
                } else if self.eat_keyword(Keyword::Drop) {
                    Some(AlterOptionAction::Drop)
                } else {
                    None
                };
                let (name, _) = self.parse_option_name()?;
                let value = self.parse_alter_option_value();
                options.push(AlterOption {
                    action,
                    name,
                    value,
                    span: self.span_from(option_start),
                });
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        }
        self.expect_punct(Punct::RightParen)?;
        Ok(options)
    }

    fn parse_alter_option_value(&mut self) -> Option<String> {
        let value = match &self.peek().kind {
            TokenKind::String(value)
            | TokenKind::Ident(value)
            | TokenKind::QuotedIdent(value)
            | TokenKind::Number(value) => value.clone(),
            TokenKind::Keyword(keyword) => keyword.as_str().to_ascii_lowercase(),
            _ => return None,
        };
        self.bump();
        Some(value)
    }

    fn parse_partition_bound(&mut self) -> Result<PartitionBound, ParseError> {
        if self.eat_keyword(Keyword::In) {
            self.expect_punct(Punct::LeftParen)?;
            let values = self.parse_expr_list()?;
            self.expect_punct(Punct::RightParen)?;
            Ok(PartitionBound::In(values))
        } else if self.eat_keyword(Keyword::From) {
            self.expect_punct(Punct::LeftParen)?;
            let from = self.parse_expr_list()?;
            self.expect_punct(Punct::RightParen)?;
            self.expect_keyword(Keyword::To)?;
            self.expect_punct(Punct::LeftParen)?;
            let to = self.parse_expr_list()?;
            self.expect_punct(Punct::RightParen)?;
            Ok(PartitionBound::FromTo { from, to })
        } else if self.eat_keyword(Keyword::With) {
            self.expect_punct(Punct::LeftParen)?;
            self.expect_word("modulus")?;
            let modulus = self.parse_expr()?;
            self.expect_punct(Punct::Comma)?;
            self.expect_word("remainder")?;
            let remainder = self.parse_expr()?;
            self.expect_punct(Punct::RightParen)?;
            Ok(PartitionBound::With {
                modulus: Box::new(modulus),
                remainder: Box::new(remainder),
            })
        } else if self.eat_keyword(Keyword::Default) {
            Ok(PartitionBound::Default)
        } else {
            Err(self.syntax_error())
        }
    }

    fn skip_balanced_parens(&mut self) -> Result<(), ParseError> {
        self.expect_punct(Punct::LeftParen)?;
        let mut depth = 1usize;
        while depth > 0 {
            if self.eat_punct(Punct::LeftParen) {
                depth += 1;
            } else if self.eat_punct(Punct::RightParen) {
                depth -= 1;
            } else if matches!(self.peek().kind, TokenKind::Eof) {
                return Err(self.syntax_error());
            } else {
                self.bump();
            }
        }
        Ok(())
    }

    fn skip_balanced_brackets(&mut self) -> Result<(), ParseError> {
        if !self.eat_punct(Punct::LeftBracket) {
            return Err(self.syntax_error());
        }
        let mut depth = 1usize;
        while depth > 0 {
            if self.eat_punct(Punct::LeftBracket) {
                depth += 1;
            } else if self.eat_punct(Punct::RightBracket) {
                depth -= 1;
            } else if matches!(self.peek().kind, TokenKind::Eof) {
                return Err(self.syntax_error());
            } else {
                self.bump();
            }
        }
        Ok(())
    }

    fn has_as_ahead(&self) -> bool {
        let mut depth = 0usize;
        let mut offset = 0usize;
        loop {
            let token = self.token_at(offset);
            match &token.kind {
                TokenKind::Eof | TokenKind::Punct(Punct::Semicolon) if depth == 0 => return false,
                TokenKind::Punct(Punct::LeftParen) => depth += 1,
                TokenKind::Punct(Punct::RightParen) => {
                    depth = depth.saturating_sub(1);
                }
                TokenKind::Keyword(Keyword::As) if depth == 0 => return true,
                TokenKind::Eof | TokenKind::Punct(Punct::Semicolon) => return false,
                _ => {}
            }
            offset += 1;
        }
    }

    fn parse_create_table(
        &mut self,
        start: usize,
        temporary: bool,
    ) -> Result<Statement, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_word_object_name()?;
        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        let mut like = Vec::new();
        let mut of_type = None;
        let mut partition_of = None;
        if self.check_keyword(Keyword::Partition)
            && matches!(self.token_at(1).kind, TokenKind::Keyword(Keyword::Of))
        {
            let partition_start = self.peek().span.start;
            self.bump();
            self.bump();
            let parent = self.parse_object_name()?;
            if self.check_punct(Punct::LeftParen) {
                self.skip_balanced_parens()?;
            }
            let bound = if self.eat_keyword(Keyword::Default) {
                PartitionBound::Default
            } else {
                self.expect_keyword(Keyword::For)?;
                self.expect_keyword(Keyword::Values)?;
                self.parse_partition_bound()?
            };
            partition_of = Some(PartitionOf {
                parent,
                bound,
                span: self.span_from(partition_start),
            });
        } else if self.eat_keyword(Keyword::Of) {
            of_type = Some(self.parse_type_reference()?);
            if self.check_punct(Punct::LeftParen) {
                self.skip_balanced_parens()?;
            }
        } else if self.has_as_ahead() {
            let columns = if self.eat_punct(Punct::LeftParen) {
                let columns = self.parse_ident_list()?;
                self.expect_punct(Punct::RightParen)?;
                columns
            } else {
                Vec::new()
            };
            let mut using = None;
            let mut storage_parameters = Vec::new();
            let mut tablespace = None;
            let mut on_commit = None;
            loop {
                if self.eat_keyword(Keyword::Using) {
                    using = Some(self.parse_ident()?);
                } else if self.check_keyword(Keyword::With)
                    && matches!(self.token_at(1).kind, TokenKind::Punct(Punct::LeftParen))
                {
                    self.bump();
                    self.bump();
                    if !self.check_punct(Punct::RightParen) {
                        loop {
                            storage_parameters.push(self.parse_storage_parameter()?);
                            if !self.eat_punct(Punct::Comma) {
                                break;
                            }
                        }
                    }
                    self.expect_punct(Punct::RightParen)?;
                } else if self.eat_keyword(Keyword::Tablespace) {
                    tablespace = Some(self.parse_object_name()?);
                } else if self.eat_keyword(Keyword::On) {
                    self.expect_keyword(Keyword::Commit)?;
                    let action = if self.eat_word("preserve") {
                        self.expect_word("rows")?;
                        "PRESERVE ROWS"
                    } else if self.eat_keyword(Keyword::Delete) {
                        self.expect_word("rows")?;
                        "DELETE ROWS"
                    } else if self.eat_keyword(Keyword::Drop) {
                        "DROP"
                    } else {
                        return Err(self.syntax_error());
                    };
                    on_commit = Some(action.to_string());
                } else {
                    break;
                }
            }
            self.expect_keyword(Keyword::As)?;
            let (query, execute) = if self.check_keyword(Keyword::Execute) {
                let execute = self.parse_execute()?;
                let span = Span::empty(self.peek().span.start);
                let query = Box::new(SelectStmt {
                    with: None,
                    body: SelectBody::Simple(Box::new(SimpleSelect {
                        distinct: None,
                        targets: Vec::new(),
                        into: None,
                        from: Vec::new(),
                        selection: None,
                        group_by: Vec::new(),
                        having: None,
                        window: Vec::new(),
                        span,
                    })),
                    order_by: Vec::new(),
                    limit: None,
                    offset: None,
                    fetch: None,
                    locking: Vec::new(),
                    span,
                });
                (query, Some(execute))
            } else {
                (Box::new(self.parse_select_stmt()?), None)
            };
            let with_data = self.parse_with_data()?;
            return Ok(Statement::CreateTableAs(CreateTableAsStmt {
                name,
                if_not_exists,
                temporary,
                columns,
                using,
                storage_parameters,
                tablespace,
                query,
                execute,
                on_commit,
                with_data,
                span: self.span_from(start),
            }));
        } else {
            self.expect_punct(Punct::LeftParen)?;
            if !self.check_punct(Punct::RightParen) {
                loop {
                    if self.eat_keyword(Keyword::Like) {
                        let like_start = self.peek().span.start;
                        let source = self.parse_object_name()?;
                        let mut options = Vec::new();
                        while self.check_word("including") || self.check_word("excluding") {
                            let prefix = self.parse_word_ident()?.value.to_ascii_uppercase();
                            let option = self.parse_word_ident()?.value.to_ascii_uppercase();
                            options.push(format!("{prefix} {option}"));
                        }
                        like.push(TableLikeClause {
                            source,
                            options,
                            span: self.span_from(like_start),
                        });
                    } else if self.starts_table_constraint() {
                        constraints.push(self.parse_table_constraint()?);
                    } else {
                        columns.push(self.parse_column_def()?);
                    }
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightParen)?;
        }
        let mut using = None;
        let mut storage_parameters = Vec::new();
        let mut tablespace = None;
        let mut partition_by = None;
        let mut inherits = Vec::new();
        let mut on_commit = None;
        loop {
            if self.eat_keyword(Keyword::Using) {
                using = Some(self.parse_ident()?);
            } else if self.check_keyword(Keyword::With)
                && matches!(self.token_at(1).kind, TokenKind::Punct(Punct::LeftParen))
            {
                self.bump();
                self.bump();
                if !self.check_punct(Punct::RightParen) {
                    loop {
                        storage_parameters.push(self.parse_storage_parameter()?);
                        if !self.eat_punct(Punct::Comma) {
                            break;
                        }
                    }
                }
                self.expect_punct(Punct::RightParen)?;
            } else if self.eat_keyword(Keyword::Tablespace) {
                tablespace = Some(self.parse_object_name()?);
            } else if self.eat_keyword(Keyword::Partition) {
                self.expect_keyword(Keyword::By)?;
                partition_by = Some(self.parse_partition_by()?);
            } else if self.eat_word("inherits") {
                self.expect_punct(Punct::LeftParen)?;
                if !self.check_punct(Punct::RightParen) {
                    loop {
                        inherits.push(self.parse_object_name()?);
                        if !self.eat_punct(Punct::Comma) {
                            break;
                        }
                    }
                }
                self.expect_punct(Punct::RightParen)?;
            } else if self.eat_keyword(Keyword::On) {
                self.expect_keyword(Keyword::Commit)?;
                let action = if self.eat_word("preserve") {
                    self.expect_word("rows")?;
                    "PRESERVE ROWS"
                } else if self.eat_keyword(Keyword::Delete) {
                    self.expect_word("rows")?;
                    "DELETE ROWS"
                } else if self.eat_keyword(Keyword::Drop) {
                    "DROP"
                } else {
                    return Err(self.syntax_error());
                };
                on_commit = Some(action.to_string());
            } else {
                break;
            }
        }
        Ok(Statement::CreateTable(CreateTableStmt {
            name,
            if_not_exists,
            temporary,
            columns,
            constraints,
            using,
            storage_parameters,
            tablespace,
            partition_by,
            of_type,
            partition_of,
            inherits,
            like,
            on_commit,
            span: self.span_from(start),
        }))
    }

    fn parse_with_data(&mut self) -> Result<Option<bool>, ParseError> {
        if !self.eat_keyword(Keyword::With) {
            return Ok(None);
        }
        let value = !self.eat_keyword(Keyword::No);
        self.expect_word("data")?;
        Ok(Some(value))
    }

    fn parse_refresh_materialized_view(
        &mut self,
        start: usize,
    ) -> Result<RefreshMaterializedViewStmt, ParseError> {
        self.expect_word("refresh")?;
        self.expect_keyword(Keyword::Materialized)?;
        self.expect_keyword(Keyword::View)?;
        let concurrently = self.eat_word("concurrently");
        let name = self.parse_object_name()?;
        let with_data = self.parse_with_data()?;
        Ok(RefreshMaterializedViewStmt {
            name,
            concurrently,
            with_data,
            span: self.span_from(start),
        })
    }

    fn parse_create_materialized_view(
        &mut self,
        start: usize,
    ) -> Result<CreateMaterializedViewStmt, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_object_name()?;
        let columns = if self.eat_punct(Punct::LeftParen) {
            let columns = self.parse_ident_list()?;
            self.expect_punct(Punct::RightParen)?;
            columns
        } else {
            Vec::new()
        };
        let using = if self.eat_keyword(Keyword::Using) {
            Some(self.parse_ident()?)
        } else {
            None
        };
        let mut storage_parameters = Vec::new();
        if self.eat_keyword(Keyword::With) {
            self.expect_punct(Punct::LeftParen)?;
            if !self.check_punct(Punct::RightParen) {
                loop {
                    storage_parameters.push(self.parse_storage_parameter()?);
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightParen)?;
        }
        let tablespace = if self.eat_keyword(Keyword::Tablespace) {
            Some(self.parse_object_name()?)
        } else {
            None
        };
        self.expect_keyword(Keyword::As)?;
        let query = Box::new(self.parse_select_stmt()?);
        let with_data = self.parse_with_data()?;
        Ok(CreateMaterializedViewStmt {
            name,
            if_not_exists,
            columns,
            using,
            storage_parameters,
            tablespace,
            query,
            with_data,
            span: self.span_from(start),
        })
    }

    fn parse_partition_by(&mut self) -> Result<PartitionBy, ParseError> {
        let start = self.peek().span.start;
        let strategy = if self.eat_keyword(Keyword::Range) {
            PartitionStrategy::Range
        } else if self.eat_keyword(Keyword::List) {
            PartitionStrategy::List
        } else if self.eat_keyword(Keyword::Hash) {
            PartitionStrategy::Hash
        } else {
            return Err(self.syntax_error());
        };
        self.expect_punct(Punct::LeftParen)?;
        let columns = self.parse_expr_list()?;
        self.expect_punct(Punct::RightParen)?;
        Ok(PartitionBy {
            strategy,
            columns,
            span: self.span_from(start),
        })
    }

    fn starts_table_constraint(&self) -> bool {
        match self.peek_keyword() {
            Some(Keyword::Constraint) => true,
            Some(Keyword::Primary) => {
                matches!(self.token_at(1).kind, TokenKind::Keyword(Keyword::Key))
            }
            Some(Keyword::Unique | Keyword::Check) => {
                matches!(self.token_at(1).kind, TokenKind::Punct(Punct::LeftParen))
            }
            Some(Keyword::Exclude) => true,
            Some(Keyword::Foreign) => {
                matches!(self.token_at(1).kind, TokenKind::Keyword(Keyword::Key))
            }
            _ => false,
        }
    }

    fn parse_column_def(&mut self) -> Result<ColumnDef, ParseError> {
        let start = self.peek().span.start;
        let name = self.parse_word_ident()?;
        let type_name = self
            .parse_type_name_with_stop(|word| matches!(word, "generated" | "stored" | "virtual"))?;
        let mut constraints = Vec::new();
        while self.starts_column_constraint() {
            constraints.push(self.parse_column_constraint()?);
        }
        Ok(ColumnDef {
            name,
            type_name,
            constraints,
            span: self.span_from(start),
        })
    }

    fn starts_column_constraint(&self) -> bool {
        self.check_word("generated")
            || matches!(
                self.peek_keyword(),
                Some(
                    Keyword::Constraint
                        | Keyword::Not
                        | Keyword::Null
                        | Keyword::Primary
                        | Keyword::Unique
                        | Keyword::Default
                        | Keyword::Check
                        | Keyword::References
                        | Keyword::Collate
                )
            )
    }

    fn parse_column_constraint(&mut self) -> Result<ColumnConstraint, ParseError> {
        let start = self.peek().span.start;
        let name = if self.eat_keyword(Keyword::Constraint) {
            Some(self.parse_ident()?)
        } else {
            None
        };
        let kind = if self.check_word("generated") {
            self.bump();
            let always = if self.eat_word("always") {
                true
            } else {
                self.expect_keyword(Keyword::By)?;
                self.expect_keyword(Keyword::Default)?;
                false
            };
            self.expect_keyword(Keyword::As)?;
            if self.eat_keyword(Keyword::Identity) {
                if self.check_punct(Punct::LeftParen) {
                    self.skip_balanced_parens()?;
                }
                ColumnConstraintKind::Identity { always }
            } else {
                self.expect_punct(Punct::LeftParen)?;
                let expr = self.parse_expr()?;
                self.expect_punct(Punct::RightParen)?;
                let stored = if self.eat_word("stored") {
                    true
                } else if self.eat_word("virtual") {
                    false
                } else {
                    true
                };
                ColumnConstraintKind::Generated { expr, stored }
            }
        } else if self.eat_keyword(Keyword::Not) {
            self.expect_keyword(Keyword::Null)?;
            ColumnConstraintKind::NotNull
        } else if self.eat_keyword(Keyword::Null) {
            ColumnConstraintKind::Null
        } else if self.eat_keyword(Keyword::Primary) {
            self.expect_keyword(Keyword::Key)?;
            ColumnConstraintKind::PrimaryKey
        } else if self.eat_keyword(Keyword::Unique) {
            ColumnConstraintKind::Unique
        } else if self.eat_keyword(Keyword::Default) {
            ColumnConstraintKind::Default(self.parse_other_operator()?)
        } else if self.eat_keyword(Keyword::Check) {
            self.expect_punct(Punct::LeftParen)?;
            let expr = self.parse_expr()?;
            self.expect_punct(Punct::RightParen)?;
            ColumnConstraintKind::Check(expr)
        } else if self.eat_keyword(Keyword::References) {
            ColumnConstraintKind::References(self.parse_reference()?)
        } else if self.eat_keyword(Keyword::Collate) {
            ColumnConstraintKind::Collate(self.parse_object_name()?)
        } else {
            return Err(self.syntax_error());
        };
        self.parse_constraint_attributes()?;
        Ok(ColumnConstraint {
            name,
            kind,
            span: self.span_from(start),
        })
    }

    fn parse_constraint_attributes(&mut self) -> Result<(), ParseError> {
        loop {
            if self.eat_keyword(Keyword::Deferrable) {
                continue;
            }
            if self.check_keyword(Keyword::No) && self.word_eq_at(1, "inherit") {
                self.bump();
                self.bump();
                continue;
            }
            if self.check_keyword(Keyword::Not) {
                let next = self.word_at(1);
                if matches!(next.as_deref(), Some("deferrable" | "valid" | "enforced")) {
                    self.bump();
                    self.bump();
                    continue;
                }
                break;
            }
            if self.eat_word("initially") {
                if !self.eat_word("deferred") {
                    self.expect_word("immediate")?;
                }
                continue;
            }
            if self.eat_word("enforced") || self.eat_word("valid") {
                continue;
            }
            if self.eat_word("match") {
                if !self.eat_word("full") && !self.eat_word("partial") {
                    let _ = self.eat_word("simple");
                }
                continue;
            }
            if self.eat_word("include") {
                self.skip_balanced_parens()?;
                continue;
            }
            if self.eat_keyword(Keyword::Using) {
                self.expect_keyword(Keyword::Index)?;
                self.expect_word("tablespace")?;
                self.parse_object_name()?;
                continue;
            }
            break;
        }
        Ok(())
    }

    fn parse_reference(&mut self) -> Result<Reference, ParseError> {
        let table = self.parse_object_name()?;
        let mut columns = Vec::new();
        if self.eat_punct(Punct::LeftParen) {
            columns = self.parse_ident_list()?;
            self.expect_punct(Punct::RightParen)?;
        }
        let mut on_delete = None;
        let mut on_update = None;
        loop {
            if self.eat_word("match") {
                if !self.eat_word("full") && !self.eat_word("partial") {
                    let _ = self.eat_word("simple");
                }
                continue;
            }
            if self.eat_keyword(Keyword::On) {
                if self.eat_keyword(Keyword::Delete) {
                    on_delete = Some(self.parse_reference_action()?);
                } else if self.eat_keyword(Keyword::Update) {
                    on_update = Some(self.parse_reference_action()?);
                } else {
                    return Err(self.syntax_error());
                }
                continue;
            }
            break;
        }
        Ok(Reference {
            table,
            columns,
            on_delete,
            on_update,
        })
    }

    fn parse_reference_action(&mut self) -> Result<ReferenceAction, ParseError> {
        if self.eat_keyword(Keyword::Cascade) {
            Ok(ReferenceAction::Cascade)
        } else if self.eat_keyword(Keyword::Restrict) {
            Ok(ReferenceAction::Restrict)
        } else if self.eat_keyword(Keyword::No) {
            self.expect_keyword(Keyword::Action)?;
            Ok(ReferenceAction::NoAction)
        } else if self.eat_keyword(Keyword::Set) {
            if self.eat_keyword(Keyword::Null) {
                Ok(ReferenceAction::SetNull)
            } else {
                self.expect_keyword(Keyword::Default)?;
                Ok(ReferenceAction::SetDefault)
            }
        } else {
            Err(self.syntax_error())
        }
    }

    fn parse_table_constraint_columns(&mut self) -> Result<Vec<Ident>, ParseError> {
        self.expect_punct(Punct::LeftParen)?;
        let mut columns = Vec::new();
        loop {
            columns.push(self.parse_name_ident()?);
            if self.check_keyword(Keyword::Without)
                && self.word_eq_at(1, "overlaps")
            {
                self.bump();
                self.bump();
            }
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_punct(Punct::RightParen)?;
        Ok(columns)
    }

    fn parse_table_constraint(&mut self) -> Result<TableConstraint, ParseError> {
        let start = self.peek().span.start;
        let name = if self.eat_keyword(Keyword::Constraint) {
            Some(self.parse_ident()?)
        } else {
            None
        };
        let kind = if self.eat_keyword(Keyword::Primary) {
            self.expect_keyword(Keyword::Key)?;
            if self.eat_keyword(Keyword::Using) {
                self.expect_keyword(Keyword::Index)?;
                TableConstraintKind::PrimaryKeyUsingIndex(self.parse_object_name()?)
            } else {
                let columns = self.parse_table_constraint_columns()?;
                TableConstraintKind::PrimaryKey(columns)
            }
        } else if self.eat_keyword(Keyword::Unique) {
            if self.eat_keyword(Keyword::Using) {
                self.expect_keyword(Keyword::Index)?;
                TableConstraintKind::UniqueUsingIndex(self.parse_object_name()?)
            } else {
                let columns = self.parse_table_constraint_columns()?;
                TableConstraintKind::Unique(columns)
            }
        } else if self.eat_keyword(Keyword::Not) {
            self.expect_keyword(Keyword::Null)?;
            TableConstraintKind::NotNull(self.parse_name_ident()?)
        } else if self.eat_keyword(Keyword::Check) {
            self.expect_punct(Punct::LeftParen)?;
            let expr = self.parse_expr()?;
            self.expect_punct(Punct::RightParen)?;
            TableConstraintKind::Check(expr)
        } else if self.eat_keyword(Keyword::Foreign) {
            self.expect_keyword(Keyword::Key)?;
            self.expect_punct(Punct::LeftParen)?;
            let columns = self.parse_ident_list()?;
            self.expect_punct(Punct::RightParen)?;
            self.expect_keyword(Keyword::References)?;
            let references = self.parse_reference()?;
            TableConstraintKind::ForeignKey {
                columns,
                references,
            }
        } else if self.check_keyword(Keyword::Exclude) {
            let kind_start = self.peek().span.start;
            self.bump();
            self.expect_keyword(Keyword::Using)?;
            let _ = self.parse_word_ident()?;
            self.expect_punct(Punct::LeftParen)?;
            loop {
                let _ = self.parse_expr()?;
                self.expect_keyword(Keyword::With)?;
                if self.peek_operator().is_some() {
                    self.bump();
                } else {
                    return Err(self.syntax_error());
                }
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            self.expect_punct(Punct::RightParen)?;
            if self.eat_word("include") {
                self.expect_punct(Punct::LeftParen)?;
                let _ = self.parse_ident_list()?;
                self.expect_punct(Punct::RightParen)?;
            }
            if self.eat_keyword(Keyword::Where) {
                let _ = self.parse_expr()?;
            }
            let raw = self
                .source
                .get(kind_start..self.prev_end)
                .unwrap_or_default()
                .trim()
                .to_string();
            TableConstraintKind::Exclude(raw)
        } else {
            return Err(self.syntax_error());
        };
        self.parse_constraint_attributes()?;
        Ok(TableConstraint {
            name,
            kind,
            span: self.span_from(start),
        })
    }

    fn parse_create_index(
        &mut self,
        start: usize,
        unique: bool,
    ) -> Result<CreateIndexStmt, ParseError> {
        let concurrently = self.eat_keyword(Keyword::Concurrently);
        let if_not_exists = self.parse_if_not_exists()?;
        let name = if self.check_keyword(Keyword::On) {
            None
        } else {
            Some(self.parse_object_name()?)
        };
        self.expect_keyword(Keyword::On)?;
        let only = self.eat_keyword(Keyword::Only);
        let table = self.parse_object_name()?;
        let method = if self.eat_keyword(Keyword::Using) {
            Some(self.parse_word_ident()?)
        } else {
            None
        };
        self.expect_punct(Punct::LeftParen)?;
        let mut columns = Vec::new();
        loop {
            let column_start = self.peek().span.start;
            let expr = self.parse_expr()?;
            let collate = if self.eat_keyword(Keyword::Collate) {
                Some(self.parse_object_name()?)
            } else {
                None
            };
            let opclass = if self.is_ident_like(0) {
                Some(self.parse_word_object_name()?)
            } else {
                None
            };
            let opclass_options = if opclass.is_some() && self.check_punct(Punct::LeftParen) {
                self.parse_storage_parameters()?
            } else {
                Vec::new()
            };
            let order = self.parse_sort_order();
            let nulls = self.parse_nulls_order()?;
            columns.push(IndexColumn {
                expr,
                collate,
                opclass,
                opclass_options,
                order,
                nulls,
                span: self.span_from(column_start),
            });
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_punct(Punct::RightParen)?;
        let include = if self.eat_word("include") {
            self.expect_punct(Punct::LeftParen)?;
            let columns = self.parse_ident_list()?;
            self.expect_punct(Punct::RightParen)?;
            columns
        } else {
            Vec::new()
        };
        let nulls_not_distinct = if self.eat_keyword(Keyword::Nulls) {
            let not = self.eat_keyword(Keyword::Not);
            self.expect_keyword(Keyword::Distinct)?;
            not
        } else {
            false
        };
        let storage_parameters = if self.eat_keyword(Keyword::With) {
            self.parse_storage_parameters()?
        } else {
            Vec::new()
        };
        let tablespace = if self.eat_keyword(Keyword::Tablespace) {
            Some(self.parse_object_name()?)
        } else {
            None
        };
        let where_clause = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(CreateIndexStmt {
            unique,
            concurrently,
            if_not_exists,
            name,
            only,
            table,
            method,
            columns,
            include,
            storage_parameters,
            tablespace,
            nulls_not_distinct,
            where_clause,
            span: self.span_from(start),
        })
    }

    fn parse_storage_parameter(&mut self) -> Result<StorageParameter, ParseError> {
        let start = self.peek().span.start;
        let mut name = self.parse_word_ident()?;
        while self.eat_punct(Punct::Dot) {
            let part = self.parse_word_ident()?;
            name.value.push('.');
            name.value.push_str(&part.value);
        }
        let value = if self.eat_operator("=") {
            self.parse_loose_value()?
        } else if matches!(
            self.peek().kind,
            TokenKind::String(_) | TokenKind::Number(_)
        ) {
            let token = self.advance();
            let literal = match token.kind {
                TokenKind::String(value) => Literal::String(value),
                TokenKind::Number(value) => Literal::Number(value),
                _ => Literal::Null,
            };
            Expr {
                kind: ExprKind::Literal(literal),
                span: token.span,
            }
        } else {
            Expr {
                kind: ExprKind::Default,
                span: name.span,
            }
        };
        Ok(StorageParameter {
            name,
            value,
            span: self.span_from(start),
        })
    }

    fn parse_storage_parameters(&mut self) -> Result<Vec<StorageParameter>, ParseError> {
        self.expect_punct(Punct::LeftParen)?;
        let mut parameters = Vec::new();
        if self.check_punct(Punct::RightParen) {
            self.bump();
            return Ok(parameters);
        }
        loop {
            parameters.push(self.parse_storage_parameter()?);
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_punct(Punct::RightParen)?;
        Ok(parameters)
    }

    fn parse_drop(&mut self, start: usize) -> Result<DropStmt, ParseError> {
        self.expect_keyword(Keyword::Drop)?;
        let object_type = if self.eat_word("materialized") {
            self.expect_keyword(Keyword::View)?;
            DropObjectType::MaterializedView
        } else if self.eat_keyword(Keyword::Tablespace) {
            DropObjectType::Tablespace
        } else if self.eat_word("trigger") {
            DropObjectType::Trigger
        } else if self.eat_word("rule") {
            DropObjectType::Rule
        } else if self.eat_word("foreign") {
            if self.eat_word("data") {
                self.expect_word("wrapper")?;
                DropObjectType::ForeignDataWrapper
            } else {
                self.expect_keyword(Keyword::Table)?;
                DropObjectType::ForeignTable
            }
        } else if self.eat_word("procedure") {
            DropObjectType::Procedure
        } else if self.eat_word("text") {
            self.expect_word("search")?;
            if self.eat_word("parser") {
                DropObjectType::TextSearchParser
            } else if self.eat_word("dictionary") {
                DropObjectType::TextSearchDictionary
            } else if self.eat_word("template") {
                DropObjectType::TextSearchTemplate
            } else {
                self.expect_word("configuration")?;
                DropObjectType::TextSearchConfiguration
            }
        } else if self.eat_word("tablespace") {
            DropObjectType::Tablespace
        } else if let Some(keyword) = self.peek_keyword() {
            let object_type = match keyword {
                Keyword::Table => DropObjectType::Table,
                Keyword::Index => DropObjectType::Index,
                Keyword::View => DropObjectType::View,
                Keyword::Sequence => DropObjectType::Sequence,
                Keyword::Schema => DropObjectType::Schema,
                Keyword::Database => DropObjectType::Database,
                Keyword::Type => DropObjectType::Type,
                Keyword::Function => DropObjectType::Function,
                Keyword::Group => DropObjectType::Role,
                Keyword::Operator => {
                    self.bump();
                    if self.eat_word("class") {
                        DropObjectType::OperatorClass
                    } else if self.eat_word("family") {
                        DropObjectType::OperatorFamily
                    } else {
                        DropObjectType::Operator
                    }
                }
                Keyword::Cast => DropObjectType::Cast,
                _ => return Err(self.syntax_error()),
            };
            if keyword != Keyword::Operator {
                self.bump();
            }
            object_type
        } else if self.eat_word("publication") {
            DropObjectType::Publication
        } else if self.eat_word("subscription") {
            DropObjectType::Subscription
        } else if self.eat_word("aggregate") {
            DropObjectType::Aggregate
        } else if self.eat_word("statistics") {
            DropObjectType::Statistics
        } else if self.eat_word("policy") {
            DropObjectType::Policy
        } else if self.eat_word("role") || self.eat_word("group") {
            DropObjectType::Role
        } else if self.eat_word("domain") {
            DropObjectType::Domain
        } else if self.eat_word("extension") {
            DropObjectType::Extension
        } else if self.eat_word("cast") {
            DropObjectType::Cast
        } else if self.eat_word("operator") {
            if self.eat_word("class") {
                DropObjectType::OperatorClass
            } else if self.eat_word("family") {
                DropObjectType::OperatorFamily
            } else {
                DropObjectType::Operator
            }
        } else if self.eat_word("server") {
            DropObjectType::Server
        } else if self.check_word("user") {
            self.bump();
            if self.eat_word("mapping") {
                DropObjectType::UserMapping
            } else {
                DropObjectType::Role
            }
        } else if self.eat_word("access") {
            self.expect_word("method")?;
            DropObjectType::AccessMethod
        } else if self.eat_word("collation") {
            DropObjectType::Collation
        } else if self.eat_word("conversion") {
            DropObjectType::Conversion
        } else if self.eat_word("language") {
            DropObjectType::Language
        } else if self.eat_word("transform") {
            DropObjectType::Transform
        } else if self.eat_word("event") {
            self.expect_word("trigger")?;
            DropObjectType::EventTrigger
        } else {
            return Err(self.syntax_error());
        };
        let concurrently =
            object_type == DropObjectType::Index && self.eat_keyword(Keyword::Concurrently);
        let if_exists = self.parse_if_exists()?;
        let mut names = Vec::new();
        let mut signatures = Vec::new();
        let mut user = None;
        let mut server = None;
        let mut transform_type = None;
        let mut transform_language = None;
        let mut relation = None;
        let mut using = None;
        let mut on_object = None;
        if object_type == DropObjectType::Trigger {
            names.push(self.parse_object_name()?);
            signatures.push(Vec::new());
            self.expect_keyword(Keyword::On)?;
            let table = self.parse_object_name()?;
            on_object = Some(table.clone());
            relation = Some(table);
        } else if object_type == DropObjectType::UserMapping {
            self.expect_keyword(Keyword::For)?;
            user = Some(self.parse_word_ident()?);
            self.expect_word("server")?;
            server = Some(self.parse_word_ident()?);
        } else if object_type == DropObjectType::Transform {
            self.expect_keyword(Keyword::For)?;
            transform_type = Some(self.parse_type_name_with_stop(|word| word == "language")?);
            self.expect_word("language")?;
            transform_language = Some(self.parse_ident()?);
        } else if object_type == DropObjectType::Cast {
            self.expect_punct(Punct::LeftParen)?;
            self.parse_type_name()?;
            self.expect_keyword(Keyword::As)?;
            self.parse_type_name()?;
            self.expect_punct(Punct::RightParen)?;
        } else if object_type == DropObjectType::Operator {
            loop {
                let object_start = self.peek().span.start;
                let operator = self.parse_operator_name()?;
                names.push(ObjectName {
                    parts: vec![Ident {
                        value: operator,
                        quoted: false,
                        span: self.span_from(object_start),
                    }],
                    span: self.span_from(object_start),
                });
                signatures.push(Vec::new());
                if self.check_punct(Punct::LeftParen) {
                    self.skip_balanced_parens()?;
                }
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        } else {
            loop {
                names.push(self.parse_object_name()?);
                let mut signature = Vec::new();
                if self.eat_punct(Punct::LeftParen) {
                    if !self.check_punct(Punct::RightParen) {
                        loop {
                            signature.push(self.parse_type_name()?);
                            if !self.eat_punct(Punct::Comma) {
                                break;
                            }
                        }
                    }
                    self.expect_punct(Punct::RightParen)?;
                }
                signatures.push(signature);
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        }
        if matches!(
            object_type,
            DropObjectType::Trigger | DropObjectType::Rule | DropObjectType::Policy
        ) && self.eat_keyword(Keyword::On)
        {
            relation = Some(self.parse_object_name()?);
        }
        if matches!(
            object_type,
            DropObjectType::OperatorClass | DropObjectType::OperatorFamily
        ) && self.eat_keyword(Keyword::Using)
        {
            using = Some(self.parse_name_ident()?);
        }
        let cascade = if self.eat_keyword(Keyword::Cascade) {
            true
        } else {
            let _ = self.eat_keyword(Keyword::Restrict);
            false
        };
        Ok(DropStmt {
            object_type,
            if_exists,
            names,
            cascade,
            user,
            server,
            transform_type,
            transform_language,
            relation,
            on_object,
            concurrently,
            using,
            signatures,
            span: self.span_from(start),
        })
    }

    fn parse_alter_table(&mut self, start: usize) -> Result<AlterTableStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        let object_kind = if self.eat_keyword(Keyword::Table) {
            "TABLE".to_string()
        } else if self.eat_keyword(Keyword::Index) {
            "INDEX".to_string()
        } else if self.eat_keyword(Keyword::View) {
            "VIEW".to_string()
        } else if self.eat_word("materialized") {
            self.expect_keyword(Keyword::View)?;
            "MATERIALIZED VIEW".to_string()
        } else if self.eat_word("foreign") {
            self.expect_keyword(Keyword::Table)?;
            "FOREIGN TABLE".to_string()
        } else if self.eat_word("tablespace") {
            "TABLESPACE".to_string()
        } else {
            return Err(self.syntax_error());
        };
        let if_exists = self.parse_if_exists()?;
        let only = self.eat_keyword(Keyword::Only);
        let table = self.parse_object_name()?;
        let mut actions = Vec::new();
        loop {
            let action = if self.eat_keyword(Keyword::Add) {
                if self.starts_table_constraint() {
                    AlterTableAction::AddConstraint(self.parse_table_constraint()?)
                } else {
                    let _ = self.eat_keyword(Keyword::Column);
                    let if_not_exists = self.parse_if_not_exists()?;
                    let column = self.parse_column_def()?;
                    AlterTableAction::AddColumn {
                        if_not_exists,
                        column,
                    }
                }
            } else if self.eat_keyword(Keyword::Drop) {
                if self.eat_keyword(Keyword::Constraint) {
                    let if_exists = self.parse_if_exists()?;
                    let name = self.parse_word_ident()?;
                    let cascade = self.eat_keyword(Keyword::Cascade);
                    let _ = self.eat_keyword(Keyword::Restrict);
                    AlterTableAction::DropConstraint {
                        if_exists,
                        name,
                        cascade,
                    }
                } else {
                    let _ = self.eat_keyword(Keyword::Column);
                    let if_exists = self.parse_if_exists()?;
                    let name = self.parse_ident()?;
                    let _ = self.eat_keyword(Keyword::Cascade);
                    let _ = self.eat_keyword(Keyword::Restrict);
                    AlterTableAction::DropColumn { if_exists, name }
                }
            } else if self.eat_keyword(Keyword::Rename) {
                if self.eat_keyword(Keyword::To) {
                    AlterTableAction::RenameTable(self.parse_ident()?)
                } else if self.eat_keyword(Keyword::Constraint) {
                    let old = self.parse_word_ident()?;
                    self.expect_keyword(Keyword::To)?;
                    let new = self.parse_word_ident()?;
                    AlterTableAction::RenameConstraint { old, new }
                } else {
                    let _ = self.eat_keyword(Keyword::Column);
                    let old = self.parse_ident()?;
                    self.expect_keyword(Keyword::To)?;
                    let new = self.parse_ident()?;
                    AlterTableAction::RenameColumn { old, new }
                }
            } else if self.eat_keyword(Keyword::Set) {
                if self.check_punct(Punct::LeftParen) {
                    AlterTableAction::SetStorageParameters(self.parse_storage_parameters()?)
                } else if self.eat_word("without") {
                    self.expect_word("cluster")?;
                    AlterTableAction::SetWithoutCluster
                } else if self.eat_word("logged") {
                    AlterTableAction::SetLogged(true)
                } else if self.eat_word("unlogged") {
                    AlterTableAction::SetLogged(false)
                } else if self.eat_keyword(Keyword::Schema) {
                    AlterTableAction::SetSchema(self.parse_ident()?)
                } else if self.eat_keyword(Keyword::Tablespace) {
                    AlterTableAction::SetTablespace(self.parse_object_name()?)
                } else if self.eat_keyword(Keyword::Schema) {
                    AlterTableAction::SetSchema(self.parse_name_ident()?)
                } else if self.eat_word("access") {
                    self.expect_word("method")?;
                    let method = if self.eat_keyword(Keyword::Default) {
                        None
                    } else {
                        Some(self.parse_name_ident()?)
                    };
                    AlterTableAction::SetAccessMethod(method)
                } else {
                    return Err(self.syntax_error());
                }
            } else if self.eat_keyword(Keyword::Reset) {
                AlterTableAction::ResetStorageParameters(self.parse_storage_parameters()?)
            } else if self.eat_word("cluster") {
                self.expect_keyword(Keyword::On)?;
                AlterTableAction::ClusterOn(self.parse_ident()?)
            } else if self.eat_word("replica") {
                self.expect_word("identity")?;
                if self.eat_word("using") {
                    self.expect_keyword(Keyword::Index)?;
                    AlterTableAction::ReplicaIdentity {
                        kind: "USING INDEX".to_string(),
                        index: Some(self.parse_object_name()?),
                    }
                } else {
                    let kind = self.parse_word_ident()?.value.to_ascii_uppercase();
                    AlterTableAction::ReplicaIdentity { kind, index: None }
                }
            } else if self.eat_word("inherit") {
                AlterTableAction::Inherit(self.parse_object_name()?)
            } else if self.check_keyword(Keyword::No)
                && self.word_eq_at(1, "inherit")
            {
                self.bump();
                self.bump();
                AlterTableAction::NoInherit(self.parse_object_name()?)
            } else if self.eat_word("attach") {
                self.expect_keyword(Keyword::Partition)?;
                let partition = self.parse_object_name()?;
                let bound = if self.eat_keyword(Keyword::Default) {
                    PartitionBound::Default
                } else if self.eat_keyword(Keyword::For) {
                    self.expect_keyword(Keyword::Values)?;
                    self.parse_partition_bound()?
                } else {
                    PartitionBound::Default
                };
                AlterTableAction::AttachPartition { partition, bound }
            } else if self.eat_word("detach") {
                self.expect_keyword(Keyword::Partition)?;
                let partition = self.parse_object_name()?;
                let concurrently = self.eat_keyword(Keyword::Concurrently);
                let finalize = self.eat_word("finalize");
                AlterTableAction::DetachPartition {
                    partition,
                    concurrently,
                    finalize,
                }
            } else if self.eat_keyword(Keyword::Alter) {
                if self.eat_keyword(Keyword::Constraint) {
                    let name = self.parse_word_ident()?;
                    let mut attributes = Vec::new();
                    while !self.at_end() && !self.check_punct(Punct::Comma) {
                        attributes.push(self.parse_word_ident()?.value.to_ascii_uppercase());
                    }
                    AlterTableAction::AlterConstraint {
                        name,
                        attributes: attributes.join(" "),
                    }
                } else {
                    let _ = self.eat_keyword(Keyword::Column);
                    let column = if let TokenKind::Number(value) = self.peek().kind.clone() {
                        let token = self.advance();
                        Ident {
                            value,
                            quoted: false,
                            span: token.span,
                        }
                    } else {
                        self.parse_word_ident()?
                    };
                    if self.eat_keyword(Keyword::Set) {
                        if self.eat_keyword(Keyword::Default) {
                            let value = self.parse_expr()?;
                            AlterTableAction::SetDefault { column, value }
                        } else if self.eat_word("statistics") {
                            let value = self.parse_expr()?;
                            AlterTableAction::SetStatistics { column, value }
                        } else if self.eat_word("storage") {
                            let value = self.parse_word_ident()?.value.to_ascii_uppercase();
                            AlterTableAction::SetStorage { column, value }
                        } else if self.eat_word("compression") {
                            let value = self.parse_word_ident()?.value.to_ascii_uppercase();
                            AlterTableAction::SetCompression { column, value }
                        } else if self.eat_word("generated") {
                            let always = if self.eat_word("always") {
                                true
                            } else {
                                self.expect_keyword(Keyword::By)?;
                                self.expect_keyword(Keyword::Default)?;
                                false
                            };
                            while self.eat_keyword(Keyword::Set) {
                                if self.eat_word("increment") {
                                    let _ = self.eat_keyword(Keyword::By);
                                    let _ = self.parse_other_operator()?;
                                } else if self.eat_word("start") {
                                    let _ = self.eat_keyword(Keyword::With);
                                    let _ = self.parse_other_operator()?;
                                } else {
                                    break;
                                }
                            }
                            let _ = self.eat_word("restart");
                            AlterTableAction::SetGenerated { column, always }
                        } else if self.eat_word("expression") {
                            self.expect_keyword(Keyword::As)?;
                            self.expect_punct(Punct::LeftParen)?;
                            let expr = self.parse_expr()?;
                            self.expect_punct(Punct::RightParen)?;
                            AlterTableAction::SetExpression { column, expr }
                        } else if self.eat_word("data") {
                            self.expect_keyword(Keyword::Type)?;
                            let type_name = self.parse_type_name()?;
                            let using = if self.eat_keyword(Keyword::Using) {
                                Some(self.parse_expr()?)
                            } else {
                                None
                            };
                            AlterTableAction::AlterColumnType {
                                column,
                                type_name,
                                using,
                            }
                        } else if self.check_punct(Punct::LeftParen) {
                            let parameters = self.parse_storage_parameters()?;
                            AlterTableAction::SetStorageParameters(parameters)
                        } else {
                            self.expect_keyword(Keyword::Not)?;
                            self.expect_keyword(Keyword::Null)?;
                            AlterTableAction::SetNotNull { column }
                        }
                    } else if self.eat_keyword(Keyword::Reset) {
                        let parameters = self.parse_storage_parameters()?;
                        AlterTableAction::ResetColumnStorageParameters { column, parameters }
                    } else if self.eat_word("expression") {
                        let if_exists = self.parse_if_exists()?;
                        AlterTableAction::DropExpression { column, if_exists }
                    } else if self.eat_keyword(Keyword::Drop) {
                        if self.eat_keyword(Keyword::Default) {
                            AlterTableAction::DropDefault { column }
                        } else if self.eat_word("identity") {
                            let if_exists = self.parse_if_exists()?;
                            AlterTableAction::DropIdentity { column, if_exists }
                        } else if self.eat_word("expression") {
                            let if_exists = self.parse_if_exists()?;
                            AlterTableAction::DropExpression { column, if_exists }
                        } else {
                            self.expect_keyword(Keyword::Not)?;
                            self.expect_keyword(Keyword::Null)?;
                            AlterTableAction::DropNotNull { column }
                        }
                    } else if self.eat_keyword(Keyword::Add) {
                        self.expect_word("generated")?;
                        let always = if self.eat_word("always") {
                            true
                        } else {
                            self.expect_keyword(Keyword::By)?;
                            self.expect_keyword(Keyword::Default)?;
                            false
                        };
                        self.expect_keyword(Keyword::As)?;
                        self.expect_keyword(Keyword::Identity)?;
                        if self.check_punct(Punct::LeftParen) {
                            self.skip_balanced_parens()?;
                        }
                        AlterTableAction::AddIdentity { column, always }
                    } else if self.eat_keyword(Keyword::Type) {
                        let type_name = self.parse_type_name()?;
                        let using = if self.eat_keyword(Keyword::Using) {
                            Some(self.parse_expr()?)
                        } else {
                            None
                        };
                        AlterTableAction::AlterColumnType {
                            column,
                            type_name,
                            using,
                        }
                    } else {
                        return Err(self.syntax_error());
                    }
                }
            } else if self.eat_word("validate") {
                self.expect_keyword(Keyword::Constraint)?;
                let if_exists = self.parse_if_exists()?;
                AlterTableAction::ValidateConstraint {
                    if_exists,
                    name: self.parse_ident()?,
                }
            } else if self.eat_word("owner") {
                self.expect_keyword(Keyword::To)?;
                AlterTableAction::OwnerTo(self.parse_ident()?)
            } else if self.eat_word("enable") {
                if self.eat_word("trigger") {
                    AlterTableAction::EnableTrigger {
                        target: self.parse_trigger_target()?,
                        mode: TriggerFireMode::Origin,
                    }
                } else if self.eat_word("replica") {
                    self.expect_word("trigger")?;
                    AlterTableAction::EnableTrigger {
                        target: self.parse_trigger_target()?,
                        mode: TriggerFireMode::Replica,
                    }
                } else if self.eat_word("always") {
                    self.expect_word("trigger")?;
                    AlterTableAction::EnableTrigger {
                        target: self.parse_trigger_target()?,
                        mode: TriggerFireMode::Always,
                    }
                } else {
                    self.expect_keyword(Keyword::Row)?;
                    self.expect_keyword(Keyword::Level)?;
                    self.expect_word("security")?;
                    AlterTableAction::RowSecurity(RowSecurityAction {
                        enable: Some(true),
                        force: None,
                    })
                }
            } else if self.eat_word("disable") {
                if self.eat_word("trigger") {
                    AlterTableAction::EnableTrigger {
                        target: self.parse_trigger_target()?,
                        mode: TriggerFireMode::Disabled,
                    }
                } else {
                    self.expect_keyword(Keyword::Row)?;
                    self.expect_keyword(Keyword::Level)?;
                    self.expect_word("security")?;
                    AlterTableAction::RowSecurity(RowSecurityAction {
                        enable: Some(false),
                        force: None,
                    })
                }
            } else if self.eat_word("force") {
                self.expect_keyword(Keyword::Row)?;
                self.expect_keyword(Keyword::Level)?;
                self.expect_word("security")?;
                AlterTableAction::RowSecurity(RowSecurityAction {
                    enable: None,
                    force: Some(true),
                })
            } else if self.eat_word("no") {
                self.expect_word("force")?;
                self.expect_keyword(Keyword::Row)?;
                self.expect_keyword(Keyword::Level)?;
                self.expect_word("security")?;
                AlterTableAction::RowSecurity(RowSecurityAction {
                    enable: None,
                    force: Some(false),
                })
            } else {
                return Err(self.syntax_error());
            };
            actions.push(action);
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        Ok(AlterTableStmt {
            object_kind,
            if_exists,
            only,
            table,
            actions,
            span: self.span_from(start),
        })
    }

    fn parse_alter_publication(
        &mut self,
        start: usize,
    ) -> Result<AlterPublicationStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_word("publication")?;
        let name = self.parse_ident()?;
        let action = if self.eat_keyword(Keyword::Add) {
            if self.eat_keyword(Keyword::Tables) {
                self.expect_keyword(Keyword::In)?;
                self.expect_keyword(Keyword::Schema)?;
                AlterPublicationAction::AddTablesInSchema(self.parse_name_list()?)
            } else {
                self.expect_keyword(Keyword::Table)?;
                AlterPublicationAction::AddTables(self.parse_name_list()?)
            }
        } else if self.eat_keyword(Keyword::Set) {
            if self.check_punct(Punct::LeftParen) {
                AlterPublicationAction::SetOptions(self.parse_raw_options()?)
            } else if self.eat_keyword(Keyword::Tables) {
                self.expect_keyword(Keyword::In)?;
                self.expect_keyword(Keyword::Schema)?;
                AlterPublicationAction::SetTablesInSchema(self.parse_name_list()?)
            } else {
                self.expect_keyword(Keyword::Table)?;
                AlterPublicationAction::SetTables(self.parse_name_list()?)
            }
        } else if self.eat_keyword(Keyword::Drop) {
            if self.eat_keyword(Keyword::Tables) {
                self.expect_keyword(Keyword::In)?;
                self.expect_keyword(Keyword::Schema)?;
                AlterPublicationAction::DropTablesInSchema(self.parse_name_list()?)
            } else {
                self.expect_keyword(Keyword::Table)?;
                AlterPublicationAction::DropTables(self.parse_name_list()?)
            }
        } else if self.eat_keyword(Keyword::Rename) {
            self.expect_keyword(Keyword::To)?;
            AlterPublicationAction::RenameTo(self.parse_ident()?)
        } else if self.eat_word("owner") {
            self.expect_keyword(Keyword::To)?;
            AlterPublicationAction::OwnerTo(self.parse_ident()?)
        } else {
            return Err(self.syntax_error());
        };
        Ok(AlterPublicationStmt {
            name,
            action,
            span: self.span_from(start),
        })
    }

    fn parse_alter_subscription(
        &mut self,
        start: usize,
    ) -> Result<AlterSubscriptionStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_word("subscription")?;
        let name = self.parse_ident()?;
        let action = if self.eat_word("connection") {
            AlterSubscriptionAction::Connection(self.parse_string()?)
        } else if self.eat_keyword(Keyword::Set) {
            if self.check_punct(Punct::LeftParen) {
                AlterSubscriptionAction::SetOptions(self.parse_raw_options()?)
            } else {
                self.expect_word("publication")?;
                AlterSubscriptionAction::SetPublication(self.parse_publication_list()?)
            }
        } else if self.eat_keyword(Keyword::Add) {
            self.expect_word("publication")?;
            AlterSubscriptionAction::AddPublication(self.parse_publication_list()?)
        } else if self.eat_keyword(Keyword::Drop) {
            self.expect_word("publication")?;
            AlterSubscriptionAction::DropPublication(self.parse_publication_list()?)
        } else if self.eat_word("refresh") {
            self.expect_word("publication")?;
            AlterSubscriptionAction::RefreshPublication
        } else if self.eat_word("enable") {
            AlterSubscriptionAction::Enable
        } else if self.eat_word("disable") {
            AlterSubscriptionAction::Disable
        } else if self.eat_keyword(Keyword::Rename) {
            self.expect_keyword(Keyword::To)?;
            AlterSubscriptionAction::RenameTo(self.parse_ident()?)
        } else {
            return Err(self.syntax_error());
        };
        Ok(AlterSubscriptionStmt {
            name,
            action,
            span: self.span_from(start),
        })
    }

    fn parse_alter_text_search(&mut self, start: usize) -> Result<AlterTextSearchStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_word("text")?;
        self.expect_word("search")?;
        let kind = self.parse_text_search_kind()?;
        let if_exists = self.parse_if_exists()?;
        let name = self.parse_object_name()?;
        let action = if self.check_punct(Punct::LeftParen) {
            TextSearchAction::Options(self.parse_raw_options()?)
        } else if self.eat_keyword(Keyword::Add) {
            self.expect_word("mapping")?;
            self.expect_keyword(Keyword::For)?;
            let token_types = self.parse_ident_list()?;
            self.expect_keyword(Keyword::With)?;
            TextSearchAction::AddMapping {
                token_types,
                dictionaries: self.parse_name_list()?,
            }
        } else if self.eat_keyword(Keyword::Alter) {
            self.expect_word("mapping")?;
            self.expect_keyword(Keyword::For)?;
            let token_types = self.parse_ident_list()?;
            self.expect_keyword(Keyword::With)?;
            TextSearchAction::AlterMapping {
                token_types,
                dictionaries: self.parse_name_list()?,
            }
        } else if self.eat_keyword(Keyword::Drop) {
            self.expect_word("mapping")?;
            let if_exists = self.parse_if_exists()?;
            self.expect_keyword(Keyword::For)?;
            TextSearchAction::DropMapping {
                if_exists,
                token_types: self.parse_ident_list()?,
            }
        } else if self.eat_keyword(Keyword::Rename) {
            self.expect_keyword(Keyword::To)?;
            TextSearchAction::RenameTo(self.parse_ident()?)
        } else if self.eat_word("owner") {
            self.expect_keyword(Keyword::To)?;
            TextSearchAction::OwnerTo(self.parse_ident()?)
        } else if self.eat_keyword(Keyword::Set) {
            self.expect_keyword(Keyword::Schema)?;
            TextSearchAction::SetSchema(self.parse_ident()?)
        } else {
            return Err(self.syntax_error());
        };
        Ok(AlterTextSearchStmt {
            kind,
            if_exists,
            name,
            action,
            span: self.span_from(start),
        })
    }

    fn parse_alter_domain(&mut self, start: usize) -> Result<AlterDomainStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_word("domain")?;
        let name = self.parse_object_name()?;
        let action = if self.eat_keyword(Keyword::Set) {
            if self.eat_keyword(Keyword::Default) {
                AlterDomainAction::SetDefault(self.parse_expr()?)
            } else if self.eat_keyword(Keyword::Not) {
                self.expect_keyword(Keyword::Null)?;
                AlterDomainAction::SetNotNull
            } else if self.eat_keyword(Keyword::Schema) {
                AlterDomainAction::SetSchema(self.parse_ident()?)
            } else {
                return Err(self.syntax_error());
            }
        } else if self.eat_keyword(Keyword::Drop) {
            if self.eat_keyword(Keyword::Default) {
                AlterDomainAction::DropDefault
            } else if self.eat_keyword(Keyword::Not) {
                self.expect_keyword(Keyword::Null)?;
                AlterDomainAction::DropNotNull
            } else if self.eat_keyword(Keyword::Constraint) {
                let if_exists = self.parse_if_exists()?;
                let name = self.parse_ident()?;
                let cascade = if self.eat_keyword(Keyword::Cascade) {
                    true
                } else {
                    let _ = self.eat_keyword(Keyword::Restrict);
                    false
                };
                AlterDomainAction::DropConstraint {
                    if_exists,
                    name,
                    cascade,
                }
            } else {
                return Err(self.syntax_error());
            }
        } else if self.eat_keyword(Keyword::Add) {
            let name = if self.eat_keyword(Keyword::Constraint) {
                Some(self.parse_ident()?)
            } else {
                None
            };
            self.expect_word("check")?;
            self.expect_punct(Punct::LeftParen)?;
            let expression = self.parse_expr()?;
            self.expect_punct(Punct::RightParen)?;
            let not_valid = if self.eat_keyword(Keyword::Not) {
                self.expect_word("valid")?;
                true
            } else {
                false
            };
            AlterDomainAction::AddConstraint {
                name,
                expression,
                not_valid,
            }
        } else if self.eat_keyword(Keyword::Rename) {
            self.expect_keyword(Keyword::Constraint)?;
            let old = self.parse_ident()?;
            self.expect_keyword(Keyword::To)?;
            let new = self.parse_ident()?;
            AlterDomainAction::RenameConstraint { old, new }
        } else if self.eat_word("validate") {
            self.expect_keyword(Keyword::Constraint)?;
            AlterDomainAction::ValidateConstraint(self.parse_ident()?)
        } else if self.eat_keyword(Keyword::Owner) {
            self.expect_keyword(Keyword::To)?;
            AlterDomainAction::OwnerTo(self.parse_ident()?)
        } else {
            return Err(self.syntax_error());
        };
        Ok(AlterDomainStmt {
            name,
            action,
            span: self.span_from(start),
        })
    }

    fn parse_alter_type(&mut self, start: usize) -> Result<AlterTypeStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_keyword(Keyword::Type)?;
        let name = self.parse_object_name()?;
        let action = if self.eat_keyword(Keyword::Add) {
            if self.eat_word("attribute") {
                let name = self.parse_word_ident()?;
                let type_name = self.parse_type_name()?;
                AlterTypeAction::AddAttribute { name, type_name }
            } else {
                self.expect_word("value")?;
                let if_not_exists = self.parse_if_not_exists()?;
                let value = self.parse_string()?;
                let position = if self.eat_word("before") {
                    Some((true, self.parse_string()?))
                } else if self.eat_word("after") {
                    Some((false, self.parse_string()?))
                } else {
                    None
                };
                AlterTypeAction::AddValue {
                    if_not_exists,
                    value,
                    position,
                }
            }
        } else if self.eat_keyword(Keyword::Drop) {
            self.expect_word("attribute")?;
            let if_exists = self.parse_if_exists()?;
            let name = self.parse_word_ident()?;
            let _ = self.eat_keyword(Keyword::Cascade);
            AlterTypeAction::DropAttribute { if_exists, name }
        } else if self.eat_keyword(Keyword::Alter) {
            self.expect_word("attribute")?;
            let attribute = self.parse_ident()?;
            self.expect_keyword(Keyword::Type)?;
            let type_name = self.parse_type_name()?;
            let _ = self.eat_keyword(Keyword::Cascade) || self.eat_keyword(Keyword::Restrict);
            AlterTypeAction::AlterAttribute {
                name: attribute,
                type_name,
            }
        } else if self.eat_keyword(Keyword::Rename) {
            if self.eat_keyword(Keyword::To) {
                AlterTypeAction::RenameTo(self.parse_ident()?)
            } else if self.eat_word("value") {
                let old = self.parse_string()?;
                self.expect_keyword(Keyword::To)?;
                let new = self.parse_string()?;
                AlterTypeAction::RenameValue { old, new }
            } else {
                self.expect_word("attribute")?;
                let old = self.parse_ident()?;
                self.expect_keyword(Keyword::To)?;
                let new = self.parse_ident()?;
                AlterTypeAction::RenameAttribute { old, new }
            }
        } else if self.eat_keyword(Keyword::Set) {
            self.expect_keyword(Keyword::Schema)?;
            AlterTypeAction::SetSchema(self.parse_ident()?)
        } else if self.eat_word("owner") {
            self.expect_keyword(Keyword::To)?;
            AlterTypeAction::OwnerTo(self.parse_ident()?)
        } else {
            return Err(self.syntax_error());
        };
        Ok(AlterTypeStmt {
            name,
            action,
            span: self.span_from(start),
        })
    }

    fn parse_alter_role(&mut self, start: usize) -> Result<AlterRoleStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        if !self.eat_word("role") && !self.eat_word("user") {
            self.expect_word("group")?;
        }
        let name = self.parse_word_ident()?;
        let action = if self.eat_keyword(Keyword::Set) {
            let parameter = self.parse_setting_name()?;
            if !self.eat_keyword(Keyword::To) && !self.eat_operator("=") {
                return Err(self.syntax_error());
            }
            AlterRoleAction::Set {
                name: parameter,
                value: self.parse_set_value_body()?,
            }
        } else if self.eat_keyword(Keyword::Reset) {
            AlterRoleAction::Reset(self.parse_setting_name()?)
        } else if self.eat_keyword(Keyword::Rename) {
            self.expect_keyword(Keyword::To)?;
            AlterRoleAction::RenameTo(self.parse_ident()?)
        } else {
            let _ = self.eat_keyword(Keyword::With);
            AlterRoleAction::Options(self.parse_role_options()?)
        };
        Ok(AlterRoleStmt {
            name,
            action,
            span: self.span_from(start),
        })
    }

    fn parse_alter_database(&mut self, start: usize) -> Result<AlterDatabaseStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_keyword(Keyword::Database)?;
        let name = self.parse_ident()?;
        let action = if self.eat_keyword(Keyword::Rename) {
            self.expect_keyword(Keyword::To)?;
            AlterDatabaseAction::RenameTo(self.parse_ident()?)
        } else if self.eat_word("owner") {
            self.expect_keyword(Keyword::To)?;
            AlterDatabaseAction::OwnerTo(self.parse_ident()?)
        } else if self.eat_keyword(Keyword::Set) {
            if self.eat_keyword(Keyword::Tablespace) {
                AlterDatabaseAction::SetTablespace(self.parse_object_name()?)
            } else {
                let parameter = self.parse_setting_name()?;
                if !self.eat_keyword(Keyword::To) && !self.eat_operator("=") {
                    return Err(self.syntax_error());
                }
                AlterDatabaseAction::Set {
                    name: parameter,
                    value: self.parse_set_value_body()?,
                }
            }
        } else if self.eat_keyword(Keyword::Reset) {
            AlterDatabaseAction::Reset(self.parse_setting_name()?)
        } else if self.eat_word("refresh") {
            self.expect_word("collation")?;
            self.expect_word("version")?;
            AlterDatabaseAction::RefreshCollation
        } else {
            let _ = self.eat_keyword(Keyword::With);
            let mut options = Vec::new();
            while !self.at_end() {
                let option_start = self.peek().span.start;
                let (mut option_name, _) = self.parse_option_name()?;
                if option_name == "CONNECTION" && self.eat_word("limit") {
                    option_name = "CONNECTION LIMIT".to_string();
                }
                let value = self.parse_raw_option_value_simple();
                options.push(RawOption {
                    name: option_name,
                    value,
                    span: self.span_from(option_start),
                });
            }
            AlterDatabaseAction::Options(options)
        };
        Ok(AlterDatabaseStmt {
            name,
            action,
            span: self.span_from(start),
        })
    }

    fn parse_alter_tablespace(&mut self, start: usize) -> Result<AlterTablespaceStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_keyword(Keyword::Tablespace)?;
        let name = self.parse_ident()?;
        let action = if self.eat_keyword(Keyword::Rename) {
            self.expect_keyword(Keyword::To)?;
            AlterTablespaceAction::RenameTo(self.parse_ident()?)
        } else if self.eat_word("owner") {
            self.expect_keyword(Keyword::To)?;
            AlterTablespaceAction::OwnerTo(self.parse_ident()?)
        } else if self.eat_keyword(Keyword::Set) {
            self.expect_punct(Punct::LeftParen)?;
            let mut options = Vec::new();
            loop {
                let option_start = self.peek().span.start;
                let option_name = self.parse_ident()?;
                let value = if self.eat_operator("=") {
                    self.parse_expr()?
                } else {
                    Expr {
                        kind: ExprKind::Literal(Literal::String("on".to_string())),
                        span: self.span_from(option_start),
                    }
                };
                options.push(StorageParameter {
                    name: option_name,
                    value,
                    span: self.span_from(option_start),
                });
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            self.expect_punct(Punct::RightParen)?;
            AlterTablespaceAction::SetOptions(options)
        } else if self.eat_keyword(Keyword::Reset) {
            self.expect_punct(Punct::LeftParen)?;
            let mut options = Vec::new();
            loop {
                options.push(self.parse_ident()?);
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            self.expect_punct(Punct::RightParen)?;
            AlterTablespaceAction::ResetOptions(options)
        } else {
            return Err(self.syntax_error());
        };
        Ok(AlterTablespaceStmt {
            name,
            action,
            span: self.span_from(start),
        })
    }

    fn parse_alter_schema(&mut self, start: usize) -> Result<AlterSchemaStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_keyword(Keyword::Schema)?;
        let name = self.parse_ident()?;
        let action = if self.eat_keyword(Keyword::Rename) {
            self.expect_keyword(Keyword::To)?;
            AlterSchemaAction::RenameTo(self.parse_ident()?)
        } else if self.eat_word("owner") {
            self.expect_keyword(Keyword::To)?;
            AlterSchemaAction::OwnerTo(self.parse_ident()?)
        } else {
            return Err(self.syntax_error());
        };
        Ok(AlterSchemaStmt {
            name,
            action,
            span: self.span_from(start),
        })
    }

    fn parse_alter_statistics(&mut self, start: usize) -> Result<AlterStatisticsStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_word("statistics")?;
        let name = self.parse_object_name()?;
        let action = if self.eat_keyword(Keyword::Rename) {
            self.expect_keyword(Keyword::To)?;
            AlterStatisticsAction::RenameTo(self.parse_ident()?)
        } else if self.eat_word("owner") {
            self.expect_keyword(Keyword::To)?;
            AlterStatisticsAction::OwnerTo(self.parse_word_ident()?)
        } else if self.eat_keyword(Keyword::Set) {
            if self.eat_keyword(Keyword::Schema) {
                AlterStatisticsAction::SetSchema(self.parse_ident()?)
            } else if self.eat_word("statistics") {
                let value = if self.eat_keyword(Keyword::Default) {
                    let span = self.span_from(start);
                    Expr {
                        kind: ExprKind::ColumnRef(ColumnRef {
                            parts: vec![Ident {
                                value: "default".to_string(),
                                quoted: false,
                                span,
                            }],
                        }),
                        span,
                    }
                } else {
                    self.parse_expr()?
                };
                AlterStatisticsAction::SetStatistics(value)
            } else {
                return Err(self.syntax_error());
            }
        } else {
            return Err(self.syntax_error());
        };
        Ok(AlterStatisticsStmt {
            name,
            action,
            span: self.span_from(start),
        })
    }

    fn parse_alter_collation(&mut self, start: usize) -> Result<AlterCollationStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_word("collation")?;
        let name = self.parse_object_name()?;
        let action = if self.eat_keyword(Keyword::Rename) {
            self.expect_keyword(Keyword::To)?;
            AlterCollationAction::RenameTo(self.parse_ident()?)
        } else if self.eat_word("owner") {
            self.expect_keyword(Keyword::To)?;
            AlterCollationAction::OwnerTo(self.parse_word_ident()?)
        } else if self.eat_keyword(Keyword::Set) {
            self.expect_keyword(Keyword::Schema)?;
            AlterCollationAction::SetSchema(self.parse_ident()?)
        } else {
            return Err(self.syntax_error());
        };
        Ok(AlterCollationStmt {
            name,
            action,
            span: self.span_from(start),
        })
    }

    fn parse_truncate(&mut self, start: usize) -> Result<TruncateStmt, ParseError> {
        self.expect_keyword(Keyword::Truncate)?;
        let _ = self.eat_keyword(Keyword::Table);
        let if_exists = if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Exists)?;
            true
        } else {
            false
        };
        let mut only = self.eat_keyword(Keyword::Only);
        let mut tables = vec![self.parse_object_name()?];
        while self.eat_punct(Punct::Comma) {
            only |= self.eat_keyword(Keyword::Only);
            tables.push(self.parse_object_name()?);
        }
        let restart_identity = if self.eat_keyword(Keyword::Restart) {
            self.expect_keyword(Keyword::Identity)?;
            Some(true)
        } else if self.eat_keyword(Keyword::Continue) {
            self.expect_keyword(Keyword::Identity)?;
            Some(false)
        } else {
            None
        };
        let cascade = if self.eat_keyword(Keyword::Cascade) {
            true
        } else {
            let _ = self.eat_keyword(Keyword::Restrict);
            false
        };
        Ok(TruncateStmt {
            tables,
            if_exists,
            only,
            restart_identity,
            cascade,
            span: self.span_from(start),
        })
    }

    fn parse_lock(&mut self, start: usize) -> Result<LockStmt, ParseError> {
        self.expect_keyword(Keyword::Lock)?;
        let _ = self.eat_keyword(Keyword::Table);
        let _ = self.eat_keyword(Keyword::Only);
        let mut tables = vec![self.parse_object_name()?];
        while self.eat_punct(Punct::Comma) {
            let _ = self.eat_keyword(Keyword::Only);
            tables.push(self.parse_object_name()?);
        }

        let mode = if self.eat_keyword(Keyword::In) {
            let mode = self.parse_lock_table_mode()?;
            self.expect_keyword(Keyword::Mode)?;
            Some(mode)
        } else if self.peek_lock_table_mode().is_some() {
            // Accept the mode without IN ... MODE for leniency.
            let mode = self.parse_lock_table_mode()?;
            let _ = self.eat_keyword(Keyword::Mode);
            Some(mode)
        } else {
            None
        };

        let nowait = self.eat_keyword(Keyword::Nowait);
        Ok(LockStmt {
            tables,
            mode,
            nowait,
            span: self.span_from(start),
        })
    }

    fn peek_lock_table_mode(&self) -> Option<LockTableMode> {
        let w0 = self.word_at(0)?.to_ascii_uppercase();
        let w1 = self.word_at(1).map(|w| w.to_ascii_uppercase());
        let w2 = self.word_at(2).map(|w| w.to_ascii_uppercase());
        match w0.as_str() {
            "ACCESS" if matches!(w1.as_deref(), Some("SHARE")) => Some(LockTableMode::AccessShare),
            "ACCESS" if matches!(w1.as_deref(), Some("EXCLUSIVE")) => {
                Some(LockTableMode::AccessExclusive)
            }
            "ROW" if matches!(w1.as_deref(), Some("SHARE")) => Some(LockTableMode::RowShare),
            "ROW" if matches!(w1.as_deref(), Some("EXCLUSIVE")) => Some(LockTableMode::RowExclusive),
            "SHARE" if matches!(w1.as_deref(), Some("UPDATE")) && matches!(w2.as_deref(), Some("EXCLUSIVE")) => {
                Some(LockTableMode::ShareUpdateExclusive)
            }
            "SHARE" if matches!(w1.as_deref(), Some("ROW")) && matches!(w2.as_deref(), Some("EXCLUSIVE")) => {
                Some(LockTableMode::ShareRowExclusive)
            }
            "SHARE" => Some(LockTableMode::Share),
            "EXCLUSIVE" => Some(LockTableMode::Exclusive),
            _ => None,
        }
    }

    fn parse_lock_table_mode(&mut self) -> Result<LockTableMode, ParseError> {
        let mode = self.peek_lock_table_mode().ok_or_else(|| self.syntax_error())?;
        match mode {
            LockTableMode::AccessShare | LockTableMode::AccessExclusive | LockTableMode::RowShare | LockTableMode::RowExclusive => {
                self.bump();
                self.bump();
            }
            LockTableMode::ShareUpdateExclusive | LockTableMode::ShareRowExclusive => {
                self.bump();
                self.bump();
                self.bump();
            }
            LockTableMode::Share | LockTableMode::Exclusive => {
                self.bump();
            }
        }
        Ok(mode)
    }

    // -- transactions and settings ----------------------------------------

    fn parse_transaction(&mut self) -> Result<TransactionStmt, ParseError> {
        let start = self.peek().span.start;
        if self.check_word("abort") {
            self.bump();
            let _ = self.eat_keyword(Keyword::Work) || self.eat_keyword(Keyword::Transaction);
            return Ok(TransactionStmt {
                kind: TransactionKind::Rollback,
                modes: Vec::new(),
                savepoint: None,
                span: self.span_from(start),
            });
        }
        if self.check_word("start") {
            self.bump();
            let _ = self.eat_keyword(Keyword::Work) || self.eat_keyword(Keyword::Transaction);
            let mut modes = Vec::new();
            loop {
                if self.eat_keyword(Keyword::Isolation) {
                    self.expect_keyword(Keyword::Level)?;
                    modes.push(TransactionMode::IsolationLevel(
                        self.parse_isolation_level()?,
                    ));
                } else if self.eat_keyword(Keyword::Read) {
                    if self.eat_keyword(Keyword::Only) {
                        modes.push(TransactionMode::ReadOnly);
                    } else {
                        self.expect_keyword(Keyword::Write)?;
                        modes.push(TransactionMode::ReadWrite);
                    }
                } else if self.eat_keyword(Keyword::Deferrable) {
                    modes.push(TransactionMode::Deferrable);
                } else if self.eat_keyword(Keyword::Not) {
                    self.expect_keyword(Keyword::Deferrable)?;
                    modes.push(TransactionMode::NotDeferrable);
                } else {
                    break;
                }
                let _ = self.eat_punct(Punct::Comma);
            }
            return Ok(TransactionStmt {
                kind: TransactionKind::Begin,
                modes,
                savepoint: None,
                span: self.span_from(start),
            });
        }
        let Some(keyword) = self.peek_keyword() else {
            return Err(self.syntax_error());
        };
        self.bump();
        let mut modes = Vec::new();
        let mut savepoint = None;
        let kind = match keyword {
            Keyword::Begin => {
                let _ = self.eat_keyword(Keyword::Work) || self.eat_keyword(Keyword::Transaction);
                loop {
                    if self.eat_keyword(Keyword::Isolation) {
                        self.expect_keyword(Keyword::Level)?;
                        modes.push(TransactionMode::IsolationLevel(
                            self.parse_isolation_level()?,
                        ));
                    } else if self.eat_keyword(Keyword::Read) {
                        if self.eat_keyword(Keyword::Only) {
                            modes.push(TransactionMode::ReadOnly);
                        } else {
                            self.expect_keyword(Keyword::Write)?;
                            modes.push(TransactionMode::ReadWrite);
                        }
                    } else if self.eat_keyword(Keyword::Deferrable) {
                        modes.push(TransactionMode::Deferrable);
                    } else if self.eat_keyword(Keyword::Not) {
                        self.expect_keyword(Keyword::Deferrable)?;
                        modes.push(TransactionMode::NotDeferrable);
                    } else {
                        break;
                    }
                    let _ = self.eat_punct(Punct::Comma);
                }
                TransactionKind::Begin
            }
            Keyword::Commit | Keyword::End => {
                let _ = self.eat_keyword(Keyword::Work) || self.eat_keyword(Keyword::Transaction);
                TransactionKind::Commit
            }
            Keyword::Rollback => {
                let _ = self.eat_keyword(Keyword::Work) || self.eat_keyword(Keyword::Transaction);
                if self.eat_keyword(Keyword::To) {
                    let _ = self.eat_keyword(Keyword::Savepoint);
                    savepoint = Some(self.parse_ident()?);
                    TransactionKind::RollbackTo
                } else {
                    TransactionKind::Rollback
                }
            }
            Keyword::Savepoint => {
                savepoint = Some(self.parse_ident()?);
                TransactionKind::Savepoint
            }
            Keyword::Release => {
                let _ = self.eat_keyword(Keyword::Savepoint);
                savepoint = Some(self.parse_ident()?);
                TransactionKind::Release
            }
            _ => return Err(self.syntax_error()),
        };
        Ok(TransactionStmt {
            kind,
            modes,
            savepoint,
            span: self.span_from(start),
        })
    }

    fn parse_isolation_level(&mut self) -> Result<IsolationLevel, ParseError> {
        if self.eat_keyword(Keyword::Read) {
            if self.eat_keyword(Keyword::Uncommitted) {
                Ok(IsolationLevel::ReadUncommitted)
            } else {
                self.expect_keyword(Keyword::Committed)?;
                Ok(IsolationLevel::ReadCommitted)
            }
        } else if self.eat_keyword(Keyword::Repeatable) {
            self.expect_keyword(Keyword::Read)?;
            Ok(IsolationLevel::RepeatableRead)
        } else if self.eat_keyword(Keyword::Serializable) {
            Ok(IsolationLevel::Serializable)
        } else {
            Err(self.syntax_error())
        }
    }

    fn parse_set(&mut self) -> Result<SetStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Set)?;
        let local = self.eat_keyword(Keyword::Local);
        if !local {
            self.eat_keyword(Keyword::Session);
        }
        if self.check_keyword(Keyword::Transaction) {
            return self.parse_set_transaction_modes(start, local);
        }
        if matches!(&self.peek().kind, TokenKind::Ident(word) if word.eq_ignore_ascii_case("characteristics"))
        {
            self.bump();
            self.expect_keyword(Keyword::As)?;
            self.expect_keyword(Keyword::Transaction)?;
            return self.parse_transaction_modes(start, local);
        }
        if let Some(name) = self.parse_set_special_name() {
            let _ = self.eat_keyword(Keyword::To) || self.eat_operator("=");
            let value = if self.eat_keyword(Keyword::Default) {
                SetValue::Default
            } else {
                SetValue::Values(vec![self.parse_loose_value()?])
            };
            return Ok(SetStmt {
                local,
                name,
                value,
                span: self.span_from(start),
            });
        }
        let name = self.parse_setting_name()?;
        let is_time_zone =
            name.parts.len() == 2 && name.parts[0].value == "time" && name.parts[1].value == "zone";
        let value = if self.eat_keyword(Keyword::Default) {
            SetValue::Default
        } else if self.eat_keyword(Keyword::To) || self.eat_operator("=") || is_time_zone {
            self.parse_set_value_body()?
        } else {
            return Err(self.syntax_error());
        };
        Ok(SetStmt {
            local,
            name,
            value,
            span: self.span_from(start),
        })
    }

    fn parse_set_transaction_modes(
        &mut self,
        start: usize,
        local: bool,
    ) -> Result<SetStmt, ParseError> {
        self.expect_keyword(Keyword::Transaction)?;
        self.parse_transaction_modes(start, local)
    }

    /// Parses the mode list of `SET TRANSACTION` / `SET SESSION
    /// CHARACTERISTICS AS TRANSACTION` into ordinary parameter assignments.
    fn parse_transaction_modes(
        &mut self,
        start: usize,
        local: bool,
    ) -> Result<SetStmt, ParseError> {
        let mut last: Option<(String, String)> = None;
        loop {
            if self.eat_keyword(Keyword::Isolation) {
                self.expect_keyword(Keyword::Level)?;
                let mut words = Vec::new();
                while let Some(word) = self.peek_lower_word() {
                    if !matches!(
                        word.as_str(),
                        "read" | "uncommitted" | "committed" | "repeatable" | "serializable"
                    ) {
                        break;
                    }
                    self.bump();
                    words.push(word);
                }
                if words.is_empty() {
                    return Err(self.syntax_error());
                }
                last.get_or_insert(("transaction_isolation".to_owned(), words.join(" ")));
            } else if self.eat_keyword(Keyword::Read) {
                let only = if self.eat_keyword(Keyword::Only) {
                    true
                } else {
                    self.expect_keyword(Keyword::Write)?;
                    false
                };
                last.get_or_insert((
                    "transaction_read_only".to_owned(),
                    if only { "on" } else { "off" }.to_owned(),
                ));
            } else if self.eat_keyword(Keyword::Deferrable) {
                last.get_or_insert(("transaction_deferrable".to_owned(), "on".to_owned()));
            } else if self.eat_keyword(Keyword::Not) {
                self.expect_keyword(Keyword::Deferrable)?;
                last.get_or_insert(("transaction_deferrable".to_owned(), "off".to_owned()));
            } else {
                break;
            }
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        let Some((name, value)) = last else {
            return Err(self.syntax_error());
        };
        let span = self.peek().span;
        Ok(SetStmt {
            local,
            name: ObjectName {
                parts: vec![Ident {
                    value: name,
                    quoted: false,
                    span,
                }],
                span,
            },
            value: SetValue::Values(vec![Expr {
                kind: ExprKind::ColumnRef(ColumnRef {
                    parts: vec![Ident {
                        value,
                        quoted: false,
                        span,
                    }],
                }),
                span,
            }]),
            span: self.span_from(start),
        })
    }

    fn parse_reset(&mut self) -> Result<SetStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Reset)?;
        let name = self.parse_setting_name()?;
        Ok(SetStmt {
            local: false,
            name,
            value: SetValue::Reset,
            span: self.span_from(start),
        })
    }

    /// The current token as a lower-case word, when it is an identifier or a
    /// keyword.
    fn peek_lower_word(&self) -> Option<String> {
        match &self.peek().kind {
            TokenKind::Ident(word) => Some(word.to_ascii_lowercase()),
            TokenKind::Keyword(keyword) => Some(keyword.as_str().to_ascii_lowercase()),
            _ => None,
        }
    }

    /// Recognizes the `SET [SESSION] AUTHORIZATION` and `SET ROLE` forms, which
    /// name their target before the value instead of using `TO`/`=`.
    fn parse_set_special_name(&mut self) -> Option<ObjectName> {
        let word = match self.peek().kind {
            TokenKind::Ident(ref word) => word.to_ascii_lowercase(),
            TokenKind::Keyword(keyword) => keyword.as_str().to_ascii_lowercase(),
            _ => return None,
        };
        let canonical = match word.as_str() {
            "authorization" => "session_authorization",
            "role" => "role",
            _ => return None,
        };
        let token = self.advance();
        Some(ObjectName {
            parts: vec![Ident {
                value: canonical.to_owned(),
                quoted: false,
                span: token.span,
            }],
            span: token.span,
        })
    }

    fn parse_set_value_body(&mut self) -> Result<SetValue, ParseError> {
        if self.eat_keyword(Keyword::Default) {
            return Ok(SetValue::Default);
        }
        if self.eat_keyword(Keyword::From) {
            self.expect_keyword(Keyword::Current)?;
            return Ok(SetValue::FromCurrent);
        }
        let mut values = vec![self.parse_loose_value()?];
        while self.eat_punct(Punct::Comma) {
            values.push(self.parse_loose_value()?);
        }
        Ok(SetValue::Values(values))
    }

    fn parse_setting_name(&mut self) -> Result<ObjectName, ParseError> {
        let start = self.peek().span.start;
        let mut parts = Vec::new();
        loop {
            match self.peek().kind {
                TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => {
                    parts.push(self.parse_ident()?);
                }
                TokenKind::Keyword(keyword @ (Keyword::To | Keyword::From | Keyword::Default)) => {
                    let _ = keyword;
                    break;
                }
                TokenKind::Keyword(keyword) => {
                    let token = self.advance();
                    parts.push(Ident {
                        value: keyword.as_str().to_ascii_lowercase(),
                        quoted: false,
                        span: token.span,
                    });
                }
                TokenKind::Punct(Punct::Dot) => {
                    self.bump();
                }
                _ => break,
            }
        }
        if parts.is_empty() {
            return Err(self.syntax_error());
        }
        Ok(ObjectName {
            parts,
            span: self.span_from(start),
        })
    }

    fn parse_loose_value(&mut self) -> Result<Expr, ParseError> {
        // Bare words are accepted where a value is expected, so
        // `SET enable_seqscan = no` and `SET bytea_output TO escape` work like
        // PostgreSQL.
        let word = match &self.peek().kind {
            TokenKind::Keyword(
                keyword @ (Keyword::True | Keyword::False | Keyword::Null | Keyword::Default),
            ) => {
                let _ = keyword;
                None
            }
            TokenKind::Keyword(keyword) => {
                let lower = keyword.as_str().to_ascii_lowercase();
                Some(lower)
            }
            TokenKind::Ident(word) => {
                let lower = word.to_ascii_lowercase();
                matches!(
                    lower.as_str(),
                    "off" | "yes" | "true" | "false" | "on" | "no"
                )
                .then_some(lower)
            }
            _ => None,
        };
        if let Some(word) = word {
            let token = self.advance();
            return Ok(Expr {
                kind: ExprKind::ColumnRef(ColumnRef {
                    parts: vec![Ident {
                        value: word,
                        quoted: false,
                        span: token.span,
                    }],
                }),
                span: token.span,
            });
        }
        self.parse_expr()
    }

    fn parse_show(&mut self) -> Result<ShowStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Show)?;
        let target = if self.eat_keyword(Keyword::All) {
            ShowTarget::All
        } else {
            let name_start = self.peek().span.start;
            let mut parts = Vec::new();
            while !self.at_end() {
                match self.peek().kind {
                    TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => {
                        parts.push(self.parse_ident()?);
                    }
                    TokenKind::Keyword(_) => {
                        parts.push(self.parse_word_ident()?);
                    }
                    TokenKind::Punct(Punct::Dot) => {
                        self.bump();
                    }
                    _ => break,
                }
            }
            if parts.is_empty() {
                return Err(self.syntax_error());
            }
            ShowTarget::Name(ObjectName {
                parts,
                span: self.span_from(name_start),
            })
        };
        Ok(ShowStmt {
            target,
            span: self.span_from(start),
        })
    }

    // -- utility statements ------------------------------------------------

    fn parse_explain(&mut self) -> Result<ExplainStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Explain)?;
        let mut analyze = false;
        let mut verbose = false;
        let mut options = Vec::new();
        if self.eat_punct(Punct::LeftParen) {
            while !self.check_punct(Punct::RightParen) {
                let (name, name_span) = self.parse_option_name()?;
                let value = self.parse_option_value();
                options.push(ExplainOption {
                    name,
                    value,
                    span: self.span_from(name_span.start),
                });
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            self.expect_punct(Punct::RightParen)?;
        }
        loop {
            if self.eat_keyword(Keyword::Analyze) {
                analyze = true;
            } else if self.eat_keyword(Keyword::Verbose) {
                verbose = true;
            } else {
                break;
            }
        }
        for option in &options {
            if option.name == "ANALYZE" {
                analyze = true;
            } else if option.name == "VERBOSE" {
                verbose = true;
            }
        }
        let statement = Box::new(self.parse_statement()?);
        Ok(ExplainStmt {
            analyze,
            verbose,
            options,
            statement,
            span: self.span_from(start),
        })
    }

    fn parse_option_name(&mut self) -> Result<(String, Span), ParseError> {
        let token = self.peek().clone();
        let name = match &token.kind {
            TokenKind::Ident(value) | TokenKind::QuotedIdent(value) => value.to_ascii_uppercase(),
            TokenKind::Keyword(keyword) => keyword.as_str().to_string(),
            _ => return Err(self.syntax_error()),
        };
        self.bump();
        Ok((name, token.span))
    }

    fn parse_option_value(&mut self) -> Option<String> {
        let value = match &self.peek().kind {
            TokenKind::Ident(value) | TokenKind::QuotedIdent(value) => value.clone(),
            TokenKind::Keyword(keyword) => keyword.as_str().to_ascii_lowercase(),
            TokenKind::String(value) => value.clone(),
            TokenKind::Number(value) => value.clone(),
            TokenKind::Operator(op) if op == "=" => {
                self.bump();
                return self.parse_option_value();
            }
            _ => return None,
        };
        self.bump();
        Some(value)
    }

    fn parse_raw_options(&mut self) -> Result<Vec<RawOption>, ParseError> {
        self.expect_punct(Punct::LeftParen)?;
        self.parse_raw_options_body()
    }

    fn parse_raw_options_body(&mut self) -> Result<Vec<RawOption>, ParseError> {
        let mut options = Vec::new();
        if !self.check_punct(Punct::RightParen) {
            loop {
                let start = self.peek().span.start;
                let (name, _) = self.parse_option_name()?;
                let value = if self.check_operator("=") {
                    self.parse_raw_option_value()
                } else if matches!(
                    self.peek().kind,
                    TokenKind::String(_) | TokenKind::Number(_)
                ) {
                    let value_start = self.peek().span.start;
                    self.bump();
                    Some(
                        self.source
                            .get(value_start..self.prev_end)
                            .unwrap_or("")
                            .to_string(),
                    )
                } else {
                    None
                };
                options.push(RawOption {
                    name,
                    value,
                    span: self.span_from(start),
                });
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        }
        self.expect_punct(Punct::RightParen)?;
        Ok(options)
    }

    fn parse_raw_option_value(&mut self) -> Option<String> {
        if !self.eat_operator("=") {
            return None;
        }
        let start = self.peek().span.start;
        let mut depth = 0usize;
        while !matches!(self.peek().kind, TokenKind::Eof) {
            match self.peek().kind {
                TokenKind::Punct(Punct::Comma) if depth == 0 => break,
                TokenKind::Punct(Punct::RightParen) if depth == 0 => break,
                TokenKind::Punct(Punct::LeftParen) => {
                    depth += 1;
                    self.bump();
                }
                TokenKind::Punct(Punct::RightParen) => {
                    depth = depth.saturating_sub(1);
                    self.bump();
                }
                _ => {
                    self.bump();
                }
            }
        }
        let end = self.prev_end.max(start);
        Some(self.source.get(start..end).unwrap_or("").trim().to_string())
    }

    fn parse_name_list(&mut self) -> Result<Vec<ObjectName>, ParseError> {
        let mut names = vec![self.parse_object_name()?];
        while self.eat_punct(Punct::Comma) {
            names.push(self.parse_object_name()?);
        }
        Ok(names)
    }

    fn parse_publication_list(&mut self) -> Result<Vec<Ident>, ParseError> {
        let mut names = vec![self.parse_ident()?];
        while self.eat_punct(Punct::Comma) {
            names.push(self.parse_ident()?);
        }
        Ok(names)
    }

    fn parse_operator_name(&mut self) -> Result<String, ParseError> {
        if let Some(text) = self.peek_operator() {
            self.bump();
            return Ok(text);
        }
        Ok(self.parse_word_ident()?.value)
    }

    fn parse_number_expr(&mut self) -> Result<Expr, ParseError> {
        let token = self.peek().clone();
        match token.kind {
            TokenKind::Number(text) => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Number(text)),
                    span: token.span,
                })
            }
            _ => Err(self.syntax_error()),
        }
    }

    fn parse_copy(&mut self) -> Result<CopyStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Copy)?;
        let binary = self.eat_word("binary");
        let (table, query, statement, columns) = if self.eat_punct(Punct::LeftParen) {
            let source = if matches!(
                self.peek_keyword(),
                Some(Keyword::Select | Keyword::With | Keyword::Values | Keyword::Table)
            ) || self.check_punct(Punct::LeftParen)
            {
                (Some(Box::new(self.parse_select_stmt()?)), None)
            } else {
                (None, Some(Box::new(self.parse_statement()?)))
            };
            self.expect_punct(Punct::RightParen)?;
            (None, source.0, source.1, Vec::new())
        } else {
            let table = self.parse_object_name()?;
            let columns = if self.eat_punct(Punct::LeftParen) {
                let columns = self.parse_ident_list()?;
                self.expect_punct(Punct::RightParen)?;
                columns
            } else {
                Vec::new()
            };
            (Some(table), None, None, columns)
        };
        let direction = if self.eat_keyword(Keyword::From) {
            CopyDirection::From
        } else if self.eat_keyword(Keyword::To) {
            CopyDirection::To
        } else {
            return Err(self.syntax_error());
        };
        let target = if self.eat_keyword(Keyword::Stdin) {
            CopyTarget::Stdin
        } else if self.eat_keyword(Keyword::Stdout) {
            CopyTarget::Stdout
        } else if self.eat_keyword(Keyword::Program) {
            CopyTarget::Program(self.parse_string()?)
        } else {
            CopyTarget::File(self.parse_string()?)
        };
        let options = self.parse_copy_options()?;
        let where_clause = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(CopyStmt {
            table,
            columns,
            query,
            statement,
            binary,
            direction,
            target,
            options,
            where_clause,
            data: None,
            span: self.span_from(start),
        })
    }

    fn parse_copy_options(&mut self) -> Result<Vec<CopyOption>, ParseError> {
        let mut options = Vec::new();
        let _ = self.eat_keyword(Keyword::With);
        if self.eat_punct(Punct::LeftParen) {
            while !self.check_punct(Punct::RightParen) {
                let (name, name_span) = self.parse_option_name()?;
                let value = self.parse_copy_option_value(true);
                options.push(CopyOption {
                    name,
                    value,
                    span: self.span_from(name_span.start),
                });
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            self.expect_punct(Punct::RightParen)?;
        } else {
            while !self.at_end() && !self.check_keyword(Keyword::Where) {
                let (name, name_span) = self.parse_option_name()?;
                let value = self.parse_copy_option_value(false);
                options.push(CopyOption {
                    name,
                    value,
                    span: self.span_from(name_span.start),
                });
            }
        }
        Ok(options)
    }

    fn parse_copy_option_value(&mut self, allow_word: bool) -> Option<CopyOptionValue> {
        if self.check_punct(Punct::LeftParen) {
            self.bump();
            let columns = self.parse_ident_list().ok()?;
            if !self.eat_punct(Punct::RightParen) {
                return None;
            }
            return Some(CopyOptionValue::Columns(columns));
        }
        let value = match &self.peek().kind {
            TokenKind::String(value) => CopyOptionValue::String(value.clone()),
            TokenKind::Number(value) => CopyOptionValue::Number(value.clone()),
            TokenKind::Operator(op) if op == "*" => CopyOptionValue::Star,
            TokenKind::Ident(value) if allow_word => CopyOptionValue::Word(value.clone()),
            TokenKind::Keyword(keyword) if allow_word => {
                CopyOptionValue::Word(keyword.as_str().to_ascii_lowercase())
            }
            _ => return None,
        };
        self.bump();
        Some(value)
    }

    /// Parses `PREPARE TRANSACTION 'gid'`.
    fn parse_prepare_transaction(&mut self) -> Result<TwoPhaseStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Prepare)?;
        self.expect_keyword(Keyword::Transaction)?;
        let gid = self.parse_string()?;
        Ok(TwoPhaseStmt {
            gid,
            span: self.span_from(start),
        })
    }

    /// Parses `COMMIT PREPARED 'gid'` or `ROLLBACK PREPARED 'gid'`.
    fn parse_two_phase(&mut self) -> Result<TwoPhaseStmt, ParseError> {
        let start = self.peek().span.start;
        self.bump();
        self.expect_word("prepared")?;
        let gid = self.parse_string()?;
        Ok(TwoPhaseStmt {
            gid,
            span: self.span_from(start),
        })
    }

    fn parse_prepare(&mut self) -> Result<PrepareStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Prepare)?;
        let name = self.parse_ident()?;
        let mut param_types = Vec::new();
        if self.eat_punct(Punct::LeftParen) {
            if !self.check_punct(Punct::RightParen) {
                loop {
                    param_types.push(self.parse_type_name()?);
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightParen)?;
        }
        self.expect_keyword(Keyword::As)?;
        let statement = Box::new(self.parse_statement()?);
        Ok(PrepareStmt {
            name,
            param_types,
            statement,
            span: self.span_from(start),
        })
    }

    fn parse_execute(&mut self) -> Result<ExecuteStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Execute)?;
        let name = self.parse_ident()?;
        let mut params = Vec::new();
        if self.eat_punct(Punct::LeftParen) {
            if !self.check_punct(Punct::RightParen) {
                loop {
                    params.push(self.parse_expr()?);
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightParen)?;
        }
        Ok(ExecuteStmt {
            name,
            params,
            span: self.span_from(start),
        })
    }

    fn parse_deallocate(&mut self) -> Result<DeallocateStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Deallocate)?;
        let _ = self.eat_keyword(Keyword::Prepare);
        let target = if self.eat_keyword(Keyword::All) {
            DeallocateTarget::All
        } else {
            DeallocateTarget::Name(self.parse_ident()?)
        };
        Ok(DeallocateStmt {
            target,
            span: self.span_from(start),
        })
    }

    fn parse_load(&mut self) -> Result<LoadStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_word("load")?;
        let filename = self.parse_string()?;
        Ok(LoadStmt {
            filename,
            span: self.span_from(start),
        })
    }

    fn parse_discard(&mut self) -> Result<DiscardStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Discard)?;
        let kind = if self.eat_keyword(Keyword::All) {
            DiscardKind::All
        } else if self.eat_keyword(Keyword::Temp) || self.eat_keyword(Keyword::Temporary) {
            DiscardKind::Temp
        } else {
            let word = self.peek_word().map(|w| w.to_ascii_uppercase());
            match word.as_deref() {
                Some("PLANS") => {
                    let _ = self.advance();
                    DiscardKind::Plans
                }
                Some("SEQUENCES") => {
                    let _ = self.advance();
                    DiscardKind::Sequences
                }
                Some("TEMP") | Some("TEMPORARY") => {
                    let _ = self.advance();
                    DiscardKind::Temp
                }
                _ => return Err(self.syntax_error()),
            }
        };
        Ok(DiscardStmt {
            kind,
            span: self.span_from(start),
        })
    }

    fn parse_listen(&mut self) -> Result<ListenStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Listen)?;
        let channel = self.parse_ident()?;
        Ok(ListenStmt {
            channel,
            span: self.span_from(start),
        })
    }

    fn parse_unlisten(&mut self) -> Result<UnlistenStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Unlisten)?;
        let target = if self.check_operator("*") {
            self.bump();
            UnlistenTarget::All
        } else if self.eat_keyword(Keyword::All) {
            UnlistenTarget::All
        } else {
            UnlistenTarget::Channel(self.parse_ident()?)
        };
        Ok(UnlistenStmt {
            target,
            span: self.span_from(start),
        })
    }

    fn parse_notify(&mut self) -> Result<NotifyStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Notify)?;
        let channel = self.parse_ident()?;
        let payload = if self.eat_punct(Punct::Comma) {
            Some(self.parse_string()?)
        } else {
            None
        };
        Ok(NotifyStmt {
            channel,
            payload,
            span: self.span_from(start),
        })
    }

    fn parse_cluster(&mut self) -> Result<ClusterStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_word("cluster")?;
        let mut verbose = false;
        if self.eat_keyword(Keyword::Verbose) {
            verbose = true;
        }
        if self.at_end()
            || self.check_punct(Punct::Semicolon)
            || self.check_punct(Punct::RightParen)
        {
            return Ok(ClusterStmt {
                verbose,
                table: None,
                index: None,
                span: self.span_from(start),
            });
        }
        let table = Some(self.parse_object_name()?);
        let index = if self.eat_keyword(Keyword::Using) {
            Some(self.parse_object_name()?)
        } else {
            None
        };
        Ok(ClusterStmt {
            verbose,
            table,
            index,
            span: self.span_from(start),
        })
    }

    fn parse_vacuum(&mut self) -> Result<VacuumStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Vacuum)?;
        let mut full = false;
        let mut freeze = false;
        let mut verbose = false;
        let mut analyze = false;
        if self.eat_punct(Punct::LeftParen) {
            while !self.check_punct(Punct::RightParen) {
                let (name, _) = self.parse_option_name()?;
                let value = self.parse_option_value();
                let enabled = option_enabled(value.as_deref());
                match name.as_str() {
                    "FULL" => full = enabled,
                    "FREEZE" => freeze = enabled,
                    "VERBOSE" => verbose = enabled,
                    "ANALYZE" => analyze = enabled,
                    _ => {}
                }
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            self.expect_punct(Punct::RightParen)?;
        }
        loop {
            if self.eat_keyword(Keyword::Full) {
                full = true;
            } else if self.eat_keyword(Keyword::Freeze) {
                freeze = true;
            } else if self.eat_keyword(Keyword::Verbose) {
                verbose = true;
            } else if self.eat_keyword(Keyword::Analyze) {
                analyze = true;
            } else {
                break;
            }
        }
        let tables = if self.at_end() {
            Vec::new()
        } else {
            self.parse_vacuum_relations()?
        };
        Ok(VacuumStmt {
            full,
            freeze,
            verbose,
            analyze,
            tables,
            span: self.span_from(start),
        })
    }

    fn parse_analyze(&mut self) -> Result<AnalyzeStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Analyze)?;
        let mut verbose = false;
        if self.eat_punct(Punct::LeftParen) {
            while !self.check_punct(Punct::RightParen) {
                let (name, _) = self.parse_option_name()?;
                let value = self.parse_option_value();
                if name == "VERBOSE" {
                    verbose = option_enabled(value.as_deref());
                }
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            self.expect_punct(Punct::RightParen)?;
        }
        if self.eat_keyword(Keyword::Verbose) {
            verbose = true;
        }
        let tables = if self.at_end() {
            Vec::new()
        } else {
            self.parse_vacuum_relations()?
        };
        Ok(AnalyzeStmt {
            verbose,
            tables,
            span: self.span_from(start),
        })
    }

    fn parse_reindex(&mut self) -> Result<ReindexStmt, ParseError> {
        let start = self.peek().span.start;
        if self.check_keyword(Keyword::Reindex) {
            let _ = self.advance();
        } else {
            self.expect_word("reindex")?;
        }
        if self
            .word_at(0)
            .is_some_and(|w| w.eq_ignore_ascii_case("concurrently"))
        {
            let tok = self.peek().clone();
            return Err(ParseError::new(
                "REINDEX CONCURRENTLY is not supported",
                tok.span.start,
                "CONCURRENTLY".to_owned(),
            ));
        }
        let target = if self.eat_keyword(Keyword::Index) {
            Some(ReindexTarget::Index)
        } else if self.eat_keyword(Keyword::Table) {
            Some(ReindexTarget::Table)
        } else if self.eat_keyword(Keyword::Schema) {
            Some(ReindexTarget::Schema)
        } else if self.eat_keyword(Keyword::Database) {
            Some(ReindexTarget::Database)
        } else if self.eat_word("system") {
            Some(ReindexTarget::System)
        } else {
            None
        };
        if self
            .word_at(0)
            .is_some_and(|w| w.eq_ignore_ascii_case("concurrently"))
        {
            let tok = self.peek().clone();
            return Err(ParseError::new(
                "REINDEX CONCURRENTLY is not supported",
                tok.span.start,
                "CONCURRENTLY".to_owned(),
            ));
        }
        let name = if self.at_end() || self.check_punct(Punct::Semicolon) {
            if target.is_some() {
                return Err(self.syntax_error());
            }
            None
        } else {
            Some(self.parse_object_name()?)
        };
        Ok(ReindexStmt {
            target,
            name,
            span: self.span_from(start),
        })
    }

    fn parse_vacuum_relations(&mut self) -> Result<Vec<VacuumRelation>, ParseError> {
        let mut tables = Vec::new();
        loop {
            let start = self.peek().span.start;
            let table = self.parse_object_name()?;
            let columns = if self.eat_punct(Punct::LeftParen) {
                let columns = self.parse_ident_list()?;
                self.expect_punct(Punct::RightParen)?;
                columns
            } else {
                Vec::new()
            };
            tables.push(VacuumRelation {
                table,
                columns,
                span: self.span_from(start),
            });
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        Ok(tables)
    }

    fn parse_alter_policy(&mut self, start: usize) -> Result<AlterPolicyStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_word("policy")?;
        let name = self.parse_ident()?;
        self.expect_keyword(Keyword::On)?;
        let table = self.parse_object_name()?;
        let mut new_name = None;
        let mut roles = None;
        let mut using = None;
        let mut with_check = None;
        if self.eat_keyword(Keyword::Rename) {
            self.expect_keyword(Keyword::To)?;
            new_name = Some(self.parse_ident()?);
        }
        if self.eat_keyword(Keyword::To) {
            roles = Some(self.parse_ident_list()?);
        }
        if self.eat_keyword(Keyword::Using) {
            self.expect_punct(Punct::LeftParen)?;
            using = Some(self.parse_expr()?);
            self.expect_punct(Punct::RightParen)?;
        }
        if self.eat_keyword(Keyword::With) {
            self.expect_keyword(Keyword::Check)?;
            self.expect_punct(Punct::LeftParen)?;
            with_check = Some(self.parse_expr()?);
            self.expect_punct(Punct::RightParen)?;
        }
        Ok(AlterPolicyStmt {
            name,
            table,
            new_name,
            roles,
            using,
            with_check,
            span: self.span_from(start),
        })
    }

    fn parse_utility(&mut self, kind: &str) -> Result<UtilityStmt, ParseError> {
        let start = self.peek().span.start;
        let mut depth = 0usize;
        while !matches!(self.peek().kind, TokenKind::Eof) {
            if self.check_punct(Punct::Semicolon) && depth == 0 {
                break;
            }
            if self.check_punct(Punct::LeftParen) {
                depth += 1;
            } else if self.check_punct(Punct::RightParen) {
                depth = depth.saturating_sub(1);
            }
            self.bump();
        }
        let text = self
            .source
            .get(start..self.prev_end)
            .unwrap_or_default()
            .trim()
            .to_string();
        Ok(UtilityStmt {
            kind: kind.to_ascii_uppercase(),
            text,
            span: self.span_from(start),
        })
    }

    fn parse_call(&mut self) -> Result<CallStmt, ParseError> {
        let start = self.peek().span.start;
        self.advance(); // CALL
        let name = self.parse_word_object_name()?;
        self.expect_punct(Punct::LeftParen)?;
        let args = if self.check_punct(Punct::RightParen) {
            Vec::new()
        } else {
            self.parse_expr_list()?
        };
        self.expect_punct(Punct::RightParen)?;
        Ok(CallStmt {
            name,
            args,
            span: self.span_from(start),
        })
    }

    fn parse_declare(&mut self) -> Result<DeclareStmt, ParseError> {
        let start = self.peek().span.start;
        self.advance(); // DECLARE
        let name = self.parse_word_ident()?;
        let mut options = Vec::new();
        loop {
            if self.eat_word("binary")
                || self.eat_word("insensitive")
                || self.eat_word("asensitive")
            {
                options.push("BINARY".to_string());
            } else if self.eat_word("scroll") {
                options.push("SCROLL".to_string());
            } else if self.eat_word("no") {
                if self.eat_word("scroll") {
                    options.push("NO SCROLL".to_string());
                } else {
                    self.expect_word("hold")?;
                    options.push("WITHOUT HOLD".to_string());
                }
            } else if self.eat_keyword(Keyword::With) {
                self.expect_word("hold")?;
                options.push("WITH HOLD".to_string());
            } else if self.eat_word("cursor") {
                continue;
            } else {
                break;
            }
        }
        self.expect_keyword(Keyword::For)?;
        let query = Box::new(self.parse_select_stmt()?);
        Ok(DeclareStmt {
            name,
            options,
            query,
            span: self.span_from(start),
        })
    }

    fn parse_do(&mut self) -> Result<DoStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Do)?;
        let code = self.parse_string()?;
        let language = if self.eat_word("language") {
            Some(self.parse_word_ident()?)
        } else {
            None
        };
        Ok(DoStmt {
            code,
            language,
            span: self.span_from(start),
        })
    }

    fn parse_cursor_command(&mut self) -> Result<CursorStmt, ParseError> {
        let start = self.peek().span.start;
        let command = self.parse_word_ident()?.value.to_ascii_uppercase();
        if command == "CLOSE" {
            let name = if self.eat_keyword(Keyword::All) {
                None
            } else {
                Some(self.parse_word_ident()?)
            };
            return Ok(CursorStmt {
                command,
                direction: None,
                name,
                span: self.span_from(start),
            });
        }
        let mut direction = Vec::new();
        loop {
            match self.peek().kind.clone() {
                TokenKind::Number(text) => {
                    self.bump();
                    direction.push(text);
                }
                TokenKind::Keyword(keyword) => {
                    let word = keyword.as_str().to_ascii_lowercase();
                    if matches!(
                        word.as_str(),
                        "all"
                            | "first"
                            | "last"
                            | "next"
                            | "prior"
                            | "absolute"
                            | "relative"
                            | "forward"
                            | "backward"
                    ) {
                        self.bump();
                        direction.push(word.to_ascii_uppercase());
                    } else {
                        break;
                    }
                }
                TokenKind::Ident(ref word)
                    if matches!(
                        word.as_str(),
                        "all"
                            | "first"
                            | "last"
                            | "next"
                            | "prior"
                            | "absolute"
                            | "relative"
                            | "forward"
                            | "backward"
                    ) =>
                {
                    direction.push(self.parse_word_ident()?.value.to_ascii_uppercase());
                }
                _ => break,
            }
        }
        let _ = self.eat_keyword(Keyword::From) || self.eat_keyword(Keyword::In);
        let name = Some(self.parse_word_ident()?);
        Ok(CursorStmt {
            command,
            direction: (!direction.is_empty()).then(|| direction.join(" ")),
            name,
            span: self.span_from(start),
        })
    }

    fn parse_security_label(&mut self) -> Result<SecurityLabelStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_word("security")?;
        self.expect_word("label")?;
        let provider = if self.eat_keyword(Keyword::For) {
            Some(match self.peek().kind.clone() {
                TokenKind::String(value) => {
                    let span = self.peek().span;
                    self.bump();
                    Ident {
                        value,
                        quoted: false,
                        span,
                    }
                }
                _ => self.parse_word_ident()?,
            })
        } else {
            None
        };
        self.expect_keyword(Keyword::On)?;
        let count = comment_type_word_count(self);
        if count == 0 {
            return Err(self.syntax_error());
        }
        let mut type_words = Vec::with_capacity(count);
        for _ in 0..count {
            if let Some(word) = self.peek_word() {
                type_words.push(word.to_ascii_uppercase());
            }
            self.bump();
        }
        let object_type = type_words.join(" ");
        let object_start = self.peek().span.start;
        let mut parts = vec![self.parse_word_ident()?];
        while self.eat_punct(Punct::Dot) {
            parts.push(self.parse_word_ident()?);
        }
        let object = ObjectName {
            parts,
            span: self.span_from(object_start),
        };
        if self.eat_punct(Punct::LeftParen) {
            if !self.check_punct(Punct::RightParen) {
                loop {
                    if self.check_operator("*") {
                        self.bump();
                    } else {
                        let _ = self.parse_type_name()?;
                    }
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightParen)?;
        }
        self.expect_keyword(Keyword::Is)?;
        let label = if self.eat_keyword(Keyword::Null) {
            None
        } else {
            Some(self.parse_string()?)
        };
        Ok(SecurityLabelStmt {
            provider,
            object_type,
            object,
            label,
            span: self.span_from(start),
        })
    }

    fn parse_import_foreign_schema(&mut self) -> Result<ImportForeignSchemaStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_word("import")?;
        self.expect_word("foreign")?;
        self.expect_keyword(Keyword::Schema)?;
        let remote_schema = self.parse_word_ident()?;
        let list = if self.eat_keyword(Keyword::Limit) {
            self.expect_keyword(Keyword::To)?;
            self.expect_punct(Punct::LeftParen)?;
            let names = self.parse_ident_list()?;
            self.expect_punct(Punct::RightParen)?;
            ImportList::LimitTo(names)
        } else if self.eat_keyword(Keyword::Except) {
            self.expect_punct(Punct::LeftParen)?;
            let names = self.parse_ident_list()?;
            self.expect_punct(Punct::RightParen)?;
            ImportList::Except(names)
        } else {
            ImportList::All
        };
        self.expect_keyword(Keyword::From)?;
        self.expect_word("server")?;
        let server = self.parse_word_ident()?;
        self.expect_keyword(Keyword::Into)?;
        let local_schema = self.parse_word_ident()?;
        let options = if self.eat_word("options") {
            self.parse_raw_options()?
        } else {
            Vec::new()
        };
        Ok(ImportForeignSchemaStmt {
            remote_schema,
            server,
            local_schema,
            list,
            options,
            span: self.span_from(start),
        })
    }

    fn parse_comment(&mut self) -> Result<CommentStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Comment)?;
        self.expect_keyword(Keyword::On)?;
        let count = comment_type_word_count(self);
        if count == 0 {
            return Err(self.syntax_error());
        }
        let mut type_words = Vec::with_capacity(count);
        for _ in 0..count {
            if let Some(word) = self.peek_word() {
                type_words.push(word.to_ascii_uppercase());
            }
            self.bump();
        }
        let object_type = type_words.join(" ");
        let object_start = self.peek().span.start;
        let mut parts = if object_type == "OPERATOR" {
            let operator = self.parse_operator_name()?;
            vec![Ident {
                value: operator,
                quoted: false,
                span: self.span_from(object_start),
            }]
        } else {
            vec![self.parse_word_ident()?]
        };
        while self.eat_punct(Punct::Dot) {
            parts.push(self.parse_word_ident()?);
        }
        let object = ObjectName {
            parts,
            span: self.span_from(object_start),
        };
        let arguments = if self.eat_punct(Punct::LeftParen) {
            let mut types = Vec::new();
            if !self.check_punct(Punct::RightParen) {
                loop {
                    if self.check_operator("*") {
                        self.bump();
                    } else {
                        types.push(self.parse_type_name()?);
                    }
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightParen)?;
            Some(types)
        } else {
            None
        };
        let on_object = if self.eat_keyword(Keyword::On) {
            Some(self.parse_object_name()?)
        } else {
            None
        };
        self.expect_keyword(Keyword::Is)?;
        let comment = if self.eat_keyword(Keyword::Null) {
            None
        } else {
            Some(self.parse_string()?)
        };
        Ok(CommentStmt {
            object_type,
            object,
            arguments,
            on_object,
            comment,
            span: self.span_from(start),
        })
    }
}

fn comment_type_word_count(parser: &Parser<'_>) -> usize {
    let first = parser.word_at(0).unwrap_or_default();
    let second = parser.word_at(1).unwrap_or_default();
    match (first.as_str(), second.as_str()) {
        ("foreign", "data") => {
            if parser.word_at(2).as_deref() == Some("wrapper") {
                3
            } else {
                2
            }
        }
        ("foreign", "table")
        | ("materialized", "view")
        | ("access", "method")
        | ("event", "trigger")
        | ("large", "object")
        | ("user", "mapping")
        | ("operator", "class" | "family") => 2,
        ("text", "search") => {
            if matches!(
                parser.word_at(2).as_deref(),
                Some("configuration" | "dictionary" | "parser" | "template")
            ) {
                3
            } else {
                2
            }
        }
        ("", _) => 0,
        _ => 1,
    }
}

/// Keywords that PostgreSQL also accepts as ordinary names in expressions.
fn keyword_can_be_name(keyword: Keyword) -> bool {
    matches!(
        keyword,
        Keyword::Type
            | Keyword::Key
            | Keyword::Rows
            | Keyword::Level
            | Keyword::First
            | Keyword::Last
            | Keyword::Comment
            | Keyword::Header
            | Keyword::Csv
            | Keyword::Freeze
            | Keyword::Json
            | Keyword::Identity
            | Keyword::Local
            | Keyword::Session
            | Keyword::Left
            | Keyword::Right
            | Keyword::View
            | Keyword::Explain
            | Keyword::Set
            | Keyword::Mode
            | Keyword::Database
            | Keyword::Temporary
    )
}

fn option_enabled(value: Option<&str>) -> bool {
    match value {
        Some(value) => !matches!(value, "false" | "off" | "0" | "no"),
        None => true,
    }
}

fn is_function_option_word(word: &str) -> bool {
    matches!(
        word,
        "language"
            | "as"
            | "return"
            | "immutable"
            | "stable"
            | "volatile"
            | "strict"
            | "security"
            | "cost"
            | "rows"
            | "leakproof"
            | "parallel"
            | "called"
            | "returns"
            | "window"
            | "set"
            | "transform"
            | "support"
    )
}

fn is_interval_field(word: &str) -> bool {
    matches!(
        word,
        "year" | "month" | "day" | "hour" | "minute" | "second"
    )
}

fn decode_unicode_escapes(raw: &str, escape: char) -> Result<String, String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c != escape {
            if c == '\0' {
                return Err("invalid Unicode escape value".to_string());
            }
            out.push(c);
            index += 1;
            continue;
        }
        index += 1;
        let Some(&next) = chars.get(index) else {
            return Err("invalid Unicode escape".to_string());
        };
        if next == escape {
            out.push(escape);
            index += 1;
        } else {
            let mut code = read_unicode_code(&chars, &mut index)?;
            if (0xd800..=0xdbff).contains(&code) {
                if chars.get(index) != Some(&escape) {
                    return Err("invalid Unicode surrogate pair".to_string());
                }
                index += 1;
                let low = read_unicode_code(&chars, &mut index)?;
                if !(0xdc00..=0xdfff).contains(&low) {
                    return Err("invalid Unicode surrogate pair".to_string());
                }
                code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
            } else if (0xdc00..=0xdfff).contains(&code) {
                return Err("invalid Unicode surrogate pair".to_string());
            }
            if code == 0 {
                return Err("invalid Unicode escape value".to_string());
            }
            out.push(
                char::from_u32(code).ok_or_else(|| "invalid Unicode escape value".to_string())?,
            );
        }
    }
    Ok(out)
}

fn read_unicode_code(chars: &[char], index: &mut usize) -> Result<u32, String> {
    let digits = if chars.get(*index) == Some(&'+') {
        *index += 1;
        6
    } else {
        4
    };
    read_hex(chars, index, digits)
}

fn read_hex(chars: &[char], index: &mut usize, count: usize) -> Result<u32, String> {
    let mut value = 0u32;
    for _ in 0..count {
        let digit = chars
            .get(*index)
            .and_then(|c| c.to_digit(16))
            .ok_or_else(|| "invalid Unicode escape".to_string())?;
        value = value * 16 + digit;
        *index += 1;
    }
    Ok(value)
}