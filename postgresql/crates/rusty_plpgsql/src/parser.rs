//! Recursive-descent parser for PL/pgSQL blocks and statements.
//!
//! The token stream comes from [`rusty_sql::lexer`], so string literals,
//! dollar quoting, comments and operators follow PostgreSQL's scanner rules.
//! Embedded SQL expressions are handed back to [`rusty_sql::parse_sql`] by
//! wrapping them in a `SELECT`, which keeps one SQL grammar for both layers.

use rusty_sql::ast::{Expr, ExprKind, SelectBody, SelectItemKind, Statement};
use rusty_sql::lexer::{Punct, Token, TokenKind, lex};
use rusty_sql::parse_sql;
use rusty_sql::span::Span;

use crate::ast::{
    AliasTarget, Block, Condition, CursorParam, DeclType, Declaration, DiagnosticItem,
    ExceptionHandler, FetchDirection, IntoClause, Query, RaiseLevel, RaiseOption, RaiseOptionKind,
    SqlStmt, Stmt, Target, TransactionKind,
};
use crate::error::{PlpgsqlError, Result};
use crate::types::type_oid_for_name;

/// Parses a complete PL/pgSQL function body.
pub(crate) fn parse_program(source: &str) -> Result<Block> {
    let tokens =
        lex(source).map_err(|error| PlpgsqlError::syntax(error.message, error.position))?;
    let mut parser = Parser {
        source,
        tokens,
        index: 0,
    };
    let label = if parser.check_operator("<<") {
        parser.advance();
        let label = parser.take_name()?;
        parser.expect_operator(">>")?;
        Some(label)
    } else {
        None
    };
    let block = parser.parse_block(label)?;
    while parser.eat_semicolon() {}
    if !parser.at_eof() {
        return Err(parser.error("expected end of function body"));
    }
    Ok(block)
}

/// Parses a standalone SQL expression such as a parameter default.
pub(crate) fn parse_expression(source: &str) -> Result<Expr> {
    let tokens =
        lex(source).map_err(|error| PlpgsqlError::syntax(error.message, error.position))?;
    let mut parser = Parser {
        source,
        tokens,
        index: 0,
    };
    let expr = parser.parse_expr_until(&[], false, false)?;
    if !parser.at_eof() {
        return Err(parser.error("unexpected trailing tokens after expression"));
    }
    Ok(expr)
}

/// Words that begin a query clause after a `SELECT ... INTO` target list.
const SELECT_TAIL_WORDS: &[&str] = &[
    "from",
    "where",
    "group",
    "having",
    "window",
    "order",
    "limit",
    "offset",
    "union",
    "intersect",
    "except",
    "for",
    "fetch",
];

struct Parser<'a> {
    source: &'a str,
    tokens: Vec<Token>,
    index: usize,
}

impl Parser<'_> {
    // -- token access ------------------------------------------------------

    fn peek(&self) -> &Token {
        &self.tokens[self.index.min(self.tokens.len() - 1)]
    }

    fn token_at(&self, offset: usize) -> &Token {
        &self.tokens[(self.index + offset).min(self.tokens.len() - 1)]
    }

    fn advance(&mut self) -> Token {
        let token = self.peek().clone();
        if self.index + 1 < self.tokens.len() {
            self.index += 1;
        }
        token
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek().kind, TokenKind::Eof)
    }

    fn position(&self) -> usize {
        self.peek().span.start
    }

    fn error(&self, message: impl Into<String>) -> PlpgsqlError {
        PlpgsqlError::syntax(message, self.position())
    }

    fn token_word(token: &Token) -> Option<String> {
        match &token.kind {
            TokenKind::Ident(value) => Some(value.to_ascii_lowercase()),
            TokenKind::Keyword(keyword) => Some(keyword.as_str().to_ascii_lowercase()),
            _ => None,
        }
    }

    fn peek_word(&self) -> Option<String> {
        Self::token_word(self.peek())
    }

    fn check_word(&self, word: &str) -> bool {
        self.peek_word().as_deref() == Some(word)
    }

    fn check_word_at(&self, offset: usize, word: &str) -> bool {
        Self::token_word(self.token_at(offset)).as_deref() == Some(word)
    }

    fn eat_word(&mut self, word: &str) -> bool {
        if self.check_word(word) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_word(&mut self, word: &str) -> Result<()> {
        if self.eat_word(word) {
            Ok(())
        } else {
            Err(self.error(format!("expected {word}")))
        }
    }

    fn check_punct(&self, punct: Punct) -> bool {
        self.peek().kind == TokenKind::Punct(punct)
    }

    fn eat_punct(&mut self, punct: Punct) -> bool {
        if self.check_punct(punct) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_punct(&mut self, punct: Punct) -> Result<()> {
        if self.eat_punct(punct) {
            Ok(())
        } else {
            Err(self.error(format!("expected {}", punct.as_str())))
        }
    }

    fn eat_semicolon(&mut self) -> bool {
        self.eat_punct(Punct::Semicolon)
    }

    fn expect_semicolon(&mut self) -> Result<()> {
        self.expect_punct(Punct::Semicolon)
    }

    fn check_operator(&self, operator: &str) -> bool {
        matches!(&self.peek().kind, TokenKind::Operator(value) if value == operator)
    }

    fn eat_operator(&mut self, operator: &str) -> bool {
        if self.check_operator(operator) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_operator(&mut self, operator: &str) -> Result<()> {
        if self.eat_operator(operator) {
            Ok(())
        } else {
            Err(self.error(format!("expected {operator}")))
        }
    }

    fn take_name(&mut self) -> Result<String> {
        match &self.peek().kind {
            TokenKind::Ident(value) => {
                let value = value.clone();
                self.advance();
                Ok(value)
            }
            TokenKind::QuotedIdent(value) => {
                let value = value.clone();
                self.advance();
                Ok(value)
            }
            TokenKind::Keyword(keyword) => {
                let value = keyword.as_str().to_ascii_lowercase();
                self.advance();
                Ok(value)
            }
            _ => Err(self.error("expected identifier")),
        }
    }

    // -- blocks ------------------------------------------------------------

    fn parse_block(&mut self, label: Option<String>) -> Result<Block> {
        let start = self.position();
        let mut declarations = Vec::new();
        if self.eat_word("declare") {
            while !self.at_eof() && !self.check_word("begin") {
                declarations.push(self.parse_declaration()?);
            }
        }
        self.expect_word("begin")?;
        let body = self.parse_stmt_list(&["exception", "end"])?;
        let mut handlers = Vec::new();
        if self.eat_word("exception") {
            while !self.at_eof() && !self.check_word("end") {
                let handler_start = self.position();
                if !self.eat_word("when") {
                    return Err(self.error("expected WHEN in exception handler"));
                }
                let conditions = self.parse_conditions()?;
                self.expect_word("then")?;
                let handler_body = self.parse_stmt_list(&["when", "end"])?;
                handlers.push(ExceptionHandler {
                    conditions,
                    body: handler_body,
                    span: Span::new(handler_start, self.tokens[self.index - 1].span.end),
                });
            }
        }
        self.expect_word("end")?;
        if let Some(label) = &label {
            if let Some(word) = self.peek_word() {
                if word == *label {
                    self.advance();
                } else {
                    return Err(self.error(format!(
                        "end label \"{word}\" does not match block label \"{label}\""
                    )));
                }
            }
        }
        self.eat_semicolon();
        let end = self.tokens[self.index.saturating_sub(1)].span.end;
        Ok(Block {
            label,
            declarations,
            body,
            handlers,
            span: Span::new(start, end),
        })
    }

    fn parse_declaration(&mut self) -> Result<Declaration> {
        let start = self.position();
        let name = self.take_name()?;
        if self.eat_word("alias") {
            self.expect_word("for")?;
            let target = match &self.peek().kind {
                TokenKind::Parameter(index) => {
                    let index = *index;
                    self.advance();
                    AliasTarget::Param(index)
                }
                _ => AliasTarget::Variable(self.take_name()?),
            };
            self.expect_semicolon()?;
            return Ok(Declaration {
                name,
                kind: DeclType::Named("text".to_owned()),
                not_null: false,
                constant: false,
                default: None,
                alias: Some(target),
                span: Span::new(start, self.tokens[self.index - 1].span.end),
            });
        }
        let constant = self.eat_word("constant");
        if self.check_word("cursor")
            || self.check_word("scroll")
            || (self.check_word("no") && self.check_word_at(1, "scroll"))
        {
            return self.parse_cursor_declaration(name, start);
        }
        let type_start = self.index;
        while !self.at_eof() {
            if self.check_word("default")
                || self.check_word("not")
                || self.check_punct(Punct::Semicolon)
                || self.check_assign()
                || self.check_operator("=")
            {
                break;
            }
            self.advance();
        }
        if self.index == type_start {
            return Err(self.error("expected type name in declaration"));
        }
        let type_end = self.index;
        let type_text = self.source
            [self.tokens[type_start].span.start..self.tokens[type_end - 1].span.end]
            .trim()
            .to_owned();
        let kind = self.classify_decl_type(&self.tokens[type_start..type_end], &type_text);

        let mut not_null = false;
        while self.check_word("not") && self.check_word_at(1, "null") {
            self.advance();
            self.advance();
            not_null = true;
        }
        let default = if self.eat_default_marker() {
            Some(self.expr_until(&[";"])?)
        } else {
            None
        };
        self.expect_semicolon()?;
        Ok(Declaration {
            name,
            kind,
            not_null,
            constant,
            default,
            alias: None,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn classify_decl_type(&self, tokens: &[Token], text: &str) -> DeclType {
        if let Some(percent) = tokens.iter().position(
            |token| matches!(&token.kind, TokenKind::Operator(operator) if operator == "%"),
        ) {
            let prefix_end = tokens[percent].span.start;
            let prefix = self.source[tokens[0].span.start..prefix_end].trim();
            let suffix = tokens
                .get(percent + 1)
                .and_then(Self::token_word)
                .unwrap_or_default();
            if suffix == "rowtype" {
                return DeclType::RowType {
                    relation: prefix.to_owned(),
                };
            }
            let (relation, column) = match prefix.rsplit_once('.') {
                Some((relation, column)) => (relation.to_owned(), column.to_owned()),
                None => (prefix.to_owned(), String::new()),
            };
            return DeclType::TypeOf { relation, column };
        }
        match text.to_ascii_lowercase().as_str() {
            "record" => DeclType::Record,
            "refcursor" => DeclType::RefCursor,
            _ => DeclType::Named(text.to_owned()),
        }
    }

    fn parse_cursor_declaration(&mut self, name: String, start: usize) -> Result<Declaration> {
        let scroll = if self.eat_word("no") {
            self.expect_word("scroll")?;
            Some(false)
        } else if self.eat_word("scroll") {
            Some(true)
        } else {
            None
        };
        self.expect_word("cursor")?;
        let mut params = Vec::new();
        if self.eat_punct(Punct::LeftParen) {
            loop {
                let param_name = self.take_name()?;
                let type_start = self.index;
                let mut depth = 0i32;
                while !self.at_eof() {
                    if depth == 0
                        && (self.check_punct(Punct::Comma) || self.check_punct(Punct::RightParen))
                    {
                        break;
                    }
                    match self.peek().kind {
                        TokenKind::Punct(Punct::LeftParen | Punct::LeftBracket) => depth += 1,
                        TokenKind::Punct(Punct::RightParen | Punct::RightBracket) => depth -= 1,
                        _ => {}
                    }
                    self.advance();
                }
                if self.index == type_start {
                    return Err(self.error("expected cursor parameter type"));
                }
                let type_text = self.source
                    [self.tokens[type_start].span.start..self.tokens[self.index - 1].span.end]
                    .to_owned();
                params.push(CursorParam {
                    name: param_name,
                    type_oid: type_oid_for_name(&type_text),
                });
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            self.expect_punct(Punct::RightParen)?;
        }
        self.expect_word("for")?;
        let query = self.parse_query_source(&[";"])?;
        self.expect_semicolon()?;
        Ok(Declaration {
            name,
            kind: DeclType::Cursor {
                params,
                query,
                scroll,
            },
            not_null: false,
            constant: false,
            default: None,
            alias: None,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn eat_default_marker(&mut self) -> bool {
        self.eat_word("default") || self.eat_assign() || self.eat_operator("=")
    }
    fn check_assign(&self) -> bool {
        self.check_assign_at(0)
    }

    fn check_assign_at(&self, offset: usize) -> bool {
        match &self.token_at(offset).kind {
            TokenKind::Operator(operator) if operator == ":=" => true,
            TokenKind::Punct(Punct::Colon) => matches!(
                &self.token_at(offset + 1).kind,
                TokenKind::Operator(operator) if operator == "="
            ),
            _ => false,
        }
    }

    /// Consumes an assignment token written `:=`.
    fn eat_assign(&mut self) -> bool {
        if self.check_assign() {
            self.advance();
            if self.check_operator("=") {
                self.advance();
            }
            true
        } else {
            false
        }
    }

    fn parse_conditions(&mut self) -> Result<Vec<Condition>> {
        let mut conditions = Vec::new();
        loop {
            let condition = if self.eat_word("others") {
                Condition::Others
            } else if self.eat_word("sqlstate") {
                match &self.peek().kind {
                    TokenKind::String(code) => {
                        let code = code.clone();
                        self.advance();
                        Condition::SqlState(code)
                    }
                    _ => return Err(self.error("SQLSTATE requires a string literal")),
                }
            } else {
                Condition::Name(self.take_name()?)
            };
            conditions.push(condition);
            if !self.eat_word("or") {
                break;
            }
        }
        Ok(conditions)
    }

    // -- statement lists ---------------------------------------------------

    fn parse_stmt_list(&mut self, terminators: &[&str]) -> Result<Vec<Stmt>> {
        let mut statements = Vec::new();
        loop {
            if self.at_eof() {
                break;
            }
            if self.eat_semicolon() {
                continue;
            }
            if let Some(word) = self.peek_word() {
                if terminators.contains(&word.as_str()) {
                    break;
                }
            }
            statements.push(self.parse_stmt()?);
        }
        Ok(statements)
    }

    fn parse_stmt(&mut self) -> Result<Stmt> {
        if self.check_operator("<<") {
            self.advance();
            let label = self.take_name()?;
            self.expect_operator(">>")?;
            return self.parse_labeled(label);
        }
        if let Some(word) = self.peek_word() {
            match word.as_str() {
                "if" => return self.parse_if(),
                "case" => return self.parse_case(),
                "loop" => return self.parse_loop(None),
                "while" => return self.parse_while(None),
                "for" => return self.parse_for(None),
                "foreach" => return self.parse_foreach(None),
                "declare" | "begin" => return Ok(Stmt::Block(self.parse_block(None)?)),
                "exit" => return self.parse_exit(),
                "continue" => return self.parse_continue(),
                "return" => return self.parse_return(),
                "raise" => return self.parse_raise(),
                "perform" => return self.parse_perform(),
                "execute" => return self.parse_execute(),
                "get" => return self.parse_get_diagnostics(),
                "open" => return self.parse_open(),
                "fetch" => return self.parse_fetch(),
                "move" => return self.parse_move(),
                "close" => return self.parse_close(),
                "call" => return self.parse_call(),
                "assert" => return self.parse_assert(),
                "null" => {
                    let span = self.advance().span;
                    self.expect_semicolon()?;
                    return Ok(Stmt::Null { span });
                }
                "commit" | "rollback" => {
                    let token = self.advance();
                    let kind = if word == "commit" {
                        TransactionKind::Commit
                    } else {
                        TransactionKind::Rollback
                    };
                    while !self.at_eof() && !self.check_punct(Punct::Semicolon) {
                        self.advance();
                    }
                    self.expect_semicolon()?;
                    return Ok(Stmt::Transaction {
                        kind,
                        span: token.span,
                    });
                }
                _ => {}
            }
        }
        if self.assignment_ahead() {
            return self.parse_assignment();
        }
        self.parse_sql_statement()
    }

    fn parse_labeled(&mut self, label: String) -> Result<Stmt> {
        if self.check_word("loop") {
            self.parse_loop(Some(label))
        } else if self.check_word("while") {
            self.parse_while(Some(label))
        } else if self.check_word("for") {
            self.parse_for(Some(label))
        } else if self.check_word("foreach") {
            self.parse_foreach(Some(label))
        } else if self.check_word("begin") || self.check_word("declare") {
            Ok(Stmt::Block(self.parse_block(Some(label))?))
        } else {
            Err(self.error("expected LOOP, FOR, WHILE, FOREACH or a block after a label"))
        }
    }

    fn parse_if(&mut self) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("if")?;
        let mut branches = Vec::new();
        let condition = self.expr_until(&["then"])?;
        self.expect_word("then")?;
        let body = self.parse_stmt_list(&["elsif", "else", "end"])?;
        branches.push((condition, body));
        while self.eat_word("elsif") {
            let condition = self.expr_until(&["then"])?;
            self.expect_word("then")?;
            let body = self.parse_stmt_list(&["elsif", "else", "end"])?;
            branches.push((condition, body));
        }
        let else_body = if self.eat_word("else") {
            Some(self.parse_stmt_list(&["end"])?)
        } else {
            None
        };
        self.expect_word("end")?;
        self.expect_word("if")?;
        self.expect_semicolon()?;
        Ok(Stmt::If {
            branches,
            else_body,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn parse_case(&mut self) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("case")?;
        let operand = if self.check_word("when") {
            None
        } else {
            Some(self.expr_until(&["when"])?)
        };
        let mut whens = Vec::new();
        while self.eat_word("when") {
            let condition = self.expr_until(&["then"])?;
            self.expect_word("then")?;
            let body = self.parse_stmt_list(&["when", "else", "end"])?;
            whens.push((condition, body));
        }
        let else_body = if self.eat_word("else") {
            Some(self.parse_stmt_list(&["end"])?)
        } else {
            None
        };
        self.expect_word("end")?;
        self.expect_word("case")?;
        self.expect_semicolon()?;
        Ok(Stmt::Case {
            operand,
            whens,
            else_body,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn parse_loop(&mut self, label: Option<String>) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("loop")?;
        let body = self.parse_stmt_list(&["end"])?;
        self.expect_word("end")?;
        self.expect_word("loop")?;
        self.consume_end_label(&label);
        self.expect_semicolon()?;
        Ok(Stmt::Loop {
            label,
            body,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn parse_while(&mut self, label: Option<String>) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("while")?;
        let condition = self.expr_until(&["loop"])?;
        self.expect_word("loop")?;
        let body = self.parse_stmt_list(&["end"])?;
        self.expect_word("end")?;
        self.expect_word("loop")?;
        self.consume_end_label(&label);
        self.expect_semicolon()?;
        Ok(Stmt::While {
            label,
            condition,
            body,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn parse_for(&mut self, label: Option<String>) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("for")?;
        let var = self.take_name()?;
        self.expect_word("in")?;
        let is_range = self.check_word("reverse") || self.range_dots_ahead_in_statement();
        if is_range {
            let reverse = self.eat_word("reverse");
            let lower = self.parse_expr_until(&[], false, true)?;
            self.expect_range_dots()?;
            let upper = self.expr_until(&["by", "loop"])?;
            let step = if self.eat_word("by") {
                Some(self.expr_until(&["loop"])?)
            } else {
                None
            };
            self.expect_word("loop")?;
            let body = self.parse_stmt_list(&["end"])?;
            self.expect_word("end")?;
            self.expect_word("loop")?;
            self.consume_end_label(&label);
            self.expect_semicolon()?;
            return Ok(Stmt::ForRange {
                label,
                var,
                reverse,
                lower,
                upper,
                step,
                body,
                span: Span::new(start, self.tokens[self.index - 1].span.end),
            });
        }
        let query = self.parse_query_source(&["loop"])?;
        self.expect_word("loop")?;
        let body = self.parse_stmt_list(&["end"])?;
        self.expect_word("end")?;
        self.expect_word("loop")?;
        self.consume_end_label(&label);
        self.expect_semicolon()?;
        Ok(Stmt::ForQuery {
            label,
            var,
            query,
            body,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn parse_foreach(&mut self, label: Option<String>) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("foreach")?;
        let var = self.take_name()?;
        let slice = if self.eat_word("slice") {
            Some(self.expr_until(&["in"])?)
        } else {
            None
        };
        self.expect_word("in")?;
        self.eat_word("array");
        let array = self.expr_until(&["loop"])?;
        self.expect_word("loop")?;
        let body = self.parse_stmt_list(&["end"])?;
        self.expect_word("end")?;
        self.expect_word("loop")?;
        self.consume_end_label(&label);
        self.expect_semicolon()?;
        Ok(Stmt::ForEach {
            label,
            var,
            slice,
            array,
            body,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn consume_end_label(&mut self, label: &Option<String>) {
        if let Some(label) = label {
            if self.peek_word().as_deref() == Some(label.as_str()) {
                self.advance();
            }
        }
    }

    fn parse_exit(&mut self) -> Result<Stmt> {
        let span = self.advance().span;
        let label = self.optional_label();
        let when = if self.eat_word("when") {
            Some(self.expr_until(&[";"])?)
        } else {
            None
        };
        self.expect_semicolon()?;
        Ok(Stmt::Exit { label, when, span })
    }

    fn parse_continue(&mut self) -> Result<Stmt> {
        let span = self.advance().span;
        let label = self.optional_label();
        let when = if self.eat_word("when") {
            Some(self.expr_until(&[";"])?)
        } else {
            None
        };
        self.expect_semicolon()?;
        Ok(Stmt::Continue { label, when, span })
    }

    fn optional_label(&mut self) -> Option<String> {
        if self.check_word("when") || self.check_punct(Punct::Semicolon) {
            return None;
        }
        self.take_name().ok()
    }

    fn parse_return(&mut self) -> Result<Stmt> {
        let span = self.advance().span;
        if self.eat_word("next") {
            let value = if self.check_punct(Punct::Semicolon) {
                None
            } else {
                Some(self.expr_until(&[";"])?)
            };
            self.expect_semicolon()?;
            return Ok(Stmt::ReturnNext { value, span });
        }
        if self.eat_word("query") {
            let query = self.parse_query_source(&[";"])?;
            self.expect_semicolon()?;
            return Ok(Stmt::ReturnQuery { query, span });
        }
        let value = if self.check_punct(Punct::Semicolon) {
            None
        } else {
            Some(self.expr_until(&[";"])?)
        };
        self.expect_semicolon()?;
        Ok(Stmt::Return { value, span })
    }

    fn parse_raise(&mut self) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("raise")?;
        if self.check_punct(Punct::Semicolon) {
            self.advance();
            return Ok(Stmt::Raise {
                level: RaiseLevel::Exception,
                message: None,
                args: Vec::new(),
                options: Vec::new(),
                span: Span::new(start, self.tokens[self.index - 1].span.end),
            });
        }
        let level = match self.peek_word().as_deref() {
            Some("debug") => {
                self.advance();
                RaiseLevel::Debug
            }
            Some("log") => {
                self.advance();
                RaiseLevel::Log
            }
            Some("info") => {
                self.advance();
                RaiseLevel::Info
            }
            Some("notice") => {
                self.advance();
                RaiseLevel::Notice
            }
            Some("warning") => {
                self.advance();
                RaiseLevel::Warning
            }
            Some("exception") => {
                self.advance();
                RaiseLevel::Exception
            }
            _ => RaiseLevel::Exception,
        };
        let mut options = Vec::new();
        let message = if self.eat_word("sqlstate") {
            let value = self.parse_expr_until(&["using"], true, false)?;
            options.push(RaiseOption {
                kind: RaiseOptionKind::Errcode,
                value,
            });
            None
        } else if self.check_punct(Punct::Semicolon) || self.check_word("using") {
            None
        } else {
            Some(self.parse_expr_until(&["using"], true, false)?)
        };
        let mut args = Vec::new();
        while self.eat_punct(Punct::Comma) {
            args.push(self.parse_expr_until(&["using"], true, false)?);
        }
        if self.eat_word("using") {
            loop {
                let kind = match self.take_name()?.as_str() {
                    "errcode" => RaiseOptionKind::Errcode,
                    "message" | "errmessage" => RaiseOptionKind::Message,
                    "detail" => RaiseOptionKind::Detail,
                    "hint" => RaiseOptionKind::Hint,
                    "column" => RaiseOptionKind::Column,
                    "constraint" => RaiseOptionKind::Constraint,
                    "table" => RaiseOptionKind::Table,
                    "schema" => RaiseOptionKind::Schema,
                    "datatype" => RaiseOptionKind::Datatype,
                    other => {
                        return Err(self.error(format!("unrecognized RAISE option \"{other}\"")));
                    }
                };
                self.expect_operator("=")?;
                let value = self.parse_expr_until(&[], true, false)?;
                options.push(RaiseOption { kind, value });
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        }
        self.expect_semicolon()?;
        Ok(Stmt::Raise {
            level,
            message,
            args,
            options,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn parse_perform(&mut self) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("perform")?;
        let (text, span) = self.collect_until(&[], true)?;
        self.expect_semicolon()?;
        let statements = self
            .parse_sql_text(&format!("SELECT {text}"), span.start)
            .map_err(|error| {
                PlpgsqlError::syntax(
                    format!("invalid PERFORM query: {}", error.message),
                    error.position.unwrap_or(span.start),
                )
            })?;
        if statements.is_empty() {
            return Err(self.error("expected a query after PERFORM"));
        }
        Ok(Stmt::Perform {
            sql: text,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn parse_execute(&mut self) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("execute")?;
        let sql = self.expr_until(&["into", "using"])?;
        let mut strict = false;
        let into = if self.eat_word("into") {
            strict = self.eat_word("strict");
            Some(self.parse_into_targets(&["using"])?)
        } else {
            None
        };
        let mut using = Vec::new();
        if self.eat_word("using") {
            loop {
                using.push(self.parse_expr_until(&[], true, false)?);
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        }
        self.expect_semicolon()?;
        Ok(Stmt::Execute {
            sql,
            into,
            strict,
            using,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn parse_get_diagnostics(&mut self) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("get")?;
        let stacked = if self.eat_word("stacked") {
            true
        } else {
            self.eat_word("current");
            false
        };
        self.expect_word("diagnostics")?;
        let mut items = Vec::new();
        loop {
            let target = self.parse_target()?;
            self.expect_operator("=")?;
            let name = self.take_name()?;
            let item = match name.as_str() {
                "row_count" => DiagnosticItem::RowCount,
                "result_oid" => DiagnosticItem::ResultOid,
                "pg_routine_oid" => DiagnosticItem::PgRoutineOid,
                "pg_node_oid" => DiagnosticItem::PgNodeOid,
                "returned_sqlstate" => DiagnosticItem::ReturnedSqlstate,
                "column_name" => DiagnosticItem::ColumnName,
                "constraint_name" => DiagnosticItem::ConstraintName,
                "pg_datatype_name" => DiagnosticItem::PgDatatypeName,
                "message_text" => DiagnosticItem::MessageText,
                "table_name" => DiagnosticItem::TableName,
                "schema_name" => DiagnosticItem::SchemaName,
                "pg_exception_detail" => DiagnosticItem::PgExceptionDetail,
                "pg_exception_hint" => DiagnosticItem::PgExceptionHint,
                "pg_exception_context" => DiagnosticItem::PgExceptionContext,
                "pg_context" => DiagnosticItem::PgContext,
                other => {
                    return Err(
                        self.error(format!("unrecognized GET DIAGNOSTICS item \"{other}\""))
                    );
                }
            };
            items.push((target, item));
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_semicolon()?;
        Ok(Stmt::GetDiagnostics {
            items,
            stacked,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn parse_open(&mut self) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("open")?;
        let cursor = self.take_name()?;
        let mut args = Vec::new();
        if self.eat_punct(Punct::LeftParen) {
            if !self.check_punct(Punct::RightParen) {
                loop {
                    args.push(self.parse_expr_with(&[], true, false, true)?);
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            self.expect_punct(Punct::RightParen)?;
        }
        let scroll = if self.eat_word("no") {
            self.expect_word("scroll")?;
            Some(false)
        } else if self.eat_word("scroll") {
            Some(true)
        } else {
            None
        };
        let query = if self.eat_word("for") {
            Some(self.parse_query_source(&[";"])?)
        } else {
            None
        };
        if query.is_some() && !args.is_empty() {
            return Err(self.error("cursor arguments cannot be combined with FOR"));
        }
        self.expect_semicolon()?;
        Ok(Stmt::Open {
            cursor,
            scroll,
            query,
            args,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn parse_call(&mut self) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("call")?;
        let callee = self.expr_until(&[";"])?;
        self.expect_semicolon()?;
        Ok(Stmt::Call {
            callee,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn parse_assert(&mut self) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("assert")?;
        let condition = self.parse_expr_until(&[], true, false)?;
        let message = if self.eat_punct(Punct::Comma) {
            Some(self.parse_expr_until(&[";"], false, false)?)
        } else {
            None
        };
        self.expect_semicolon()?;
        Ok(Stmt::Assert {
            condition,
            message,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn parse_fetch(&mut self) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("fetch")?;
        let direction = self.parse_fetch_direction()?;
        self.eat_word("from");
        self.eat_word("in");
        let cursor = self.take_name()?;
        self.expect_word("into")?;
        let into = Some(self.parse_into_targets(&[])?);
        self.expect_semicolon()?;
        Ok(Stmt::Fetch {
            cursor,
            direction,
            into,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn parse_move(&mut self) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("move")?;
        let direction = self.parse_fetch_direction()?;
        self.eat_word("from");
        self.eat_word("in");
        let cursor = self.take_name()?;
        self.expect_semicolon()?;
        Ok(Stmt::Move {
            cursor,
            direction,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    /// Returns `true` when the next token ends a `FORWARD`/`BACKWARD` offset.
    fn at_cursor_name(&self) -> bool {
        self.check_word("from") || self.check_word("in") || self.check_punct(Punct::Semicolon)
    }

    fn parse_fetch_direction(&mut self) -> Result<FetchDirection> {
        Ok(match self.peek_word().as_deref() {
            Some("next") => {
                self.advance();
                FetchDirection::Next
            }
            Some("prior") => {
                self.advance();
                FetchDirection::Prior
            }
            Some("first") => {
                self.advance();
                FetchDirection::First
            }
            Some("last") => {
                self.advance();
                FetchDirection::Last
            }
            Some("all") => {
                self.advance();
                FetchDirection::All
            }
            Some("absolute") => {
                self.advance();
                FetchDirection::Absolute(self.expr_until(&["from", "in"])?)
            }
            Some("relative") => {
                self.advance();
                FetchDirection::Relative(self.expr_until(&["from", "in"])?)
            }
            Some("forward") => {
                self.advance();
                if self.eat_word("all") {
                    FetchDirection::All
                } else if self.at_cursor_name() {
                    FetchDirection::Forward(parse_expression("1")?)
                } else {
                    FetchDirection::Forward(self.expr_until(&["from", "in"])?)
                }
            }
            Some("backward") => {
                self.advance();
                if self.eat_word("all") {
                    FetchDirection::BackwardAll
                } else if self.at_cursor_name() {
                    FetchDirection::Backward(parse_expression("1")?)
                } else {
                    FetchDirection::Backward(self.expr_until(&["from", "in"])?)
                }
            }
            _ => FetchDirection::Next,
        })
    }

    fn parse_close(&mut self) -> Result<Stmt> {
        let start = self.position();
        self.expect_word("close")?;
        let cursor = self.take_name()?;
        self.expect_semicolon()?;
        Ok(Stmt::Close {
            cursor,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    // -- assignment --------------------------------------------------------

    fn assignment_ahead(&self) -> bool {
        let mut offset = 0;
        match &self.token_at(offset).kind {
            TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => {}
            _ => return false,
        }
        offset += 1;
        if self.token_at(offset).kind == TokenKind::Punct(Punct::Dot) {
            match &self.token_at(offset + 1).kind {
                TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => offset += 2,
                _ => return false,
            }
        }
        self.check_assign_at(offset)
            || matches!(&self.token_at(offset).kind, TokenKind::Operator(operator) if operator == "=")
    }

    fn parse_assignment(&mut self) -> Result<Stmt> {
        let start = self.position();
        let target = self.parse_target()?;
        if !self.eat_assign() {
            self.expect_operator("=")?;
        }
        let value = self.expr_until(&[";"])?;
        self.expect_semicolon()?;
        Ok(Stmt::Assignment {
            target,
            value,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        })
    }

    fn parse_target(&mut self) -> Result<Target> {
        let base = self.take_name()?;
        if self.eat_punct(Punct::Dot) {
            let field = self.take_name()?;
            Ok(Target::Field(base, field))
        } else {
            Ok(Target::Var(base))
        }
    }

    fn parse_into_targets(&mut self, stop_words: &[&str]) -> Result<IntoClause> {
        let mut targets = Vec::new();
        loop {
            if let Some(word) = self.peek_word() {
                if stop_words.contains(&word.as_str()) {
                    break;
                }
            }
            targets.push(self.parse_target()?);
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        Ok(IntoClause { targets })
    }

    // -- embedded SQL ------------------------------------------------------

    fn parse_sql_statement(&mut self) -> Result<Stmt> {
        let start = self.position();
        if self.check_word("select") {
            if let Some(into_index) = self.top_level_into() {
                return self.parse_select_into(start, into_index);
            }
        }
        let (text, span) = self.collect_until(&[], true)?;
        self.expect_semicolon()?;
        let statements = self.parse_sql_text(&text, span.start)?;
        let statement = statements
            .first()
            .ok_or_else(|| self.error("expected SQL statement"))?;
        let columns = select_columns(statement);
        Ok(Stmt::Sql(SqlStmt {
            sql: text,
            into: None,
            strict: false,
            columns,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        }))
    }

    /// Finds the token index of a top-level `INTO` in the pending `SELECT`.
    fn top_level_into(&self) -> Option<usize> {
        let mut depth = 0i32;
        let mut case_depth = 0i32;
        let mut index = self.index;
        while index < self.tokens.len() {
            let token = &self.tokens[index];
            if matches!(
                token.kind,
                TokenKind::Eof | TokenKind::Punct(Punct::Semicolon)
            ) {
                return None;
            }
            if depth == 0 && case_depth == 0 {
                if let Some(word) = Self::token_word(token) {
                    if word == "into" {
                        return Some(index);
                    }
                    if word == "case" {
                        case_depth += 1;
                    } else if word == "end" && case_depth > 0 {
                        case_depth -= 1;
                    }
                }
            }
            match token.kind {
                TokenKind::Punct(Punct::LeftParen | Punct::LeftBracket) => depth += 1,
                TokenKind::Punct(Punct::RightParen | Punct::RightBracket) => depth -= 1,
                _ => {}
            }
            index += 1;
        }
        None
    }

    fn parse_select_into(&mut self, start: usize, into_index: usize) -> Result<Stmt> {
        let select_token = self.peek().clone();
        let into_token = self.tokens[into_index].clone();
        let list_text = self.source[select_token.span.end..into_token.span.start]
            .trim()
            .to_owned();
        if list_text.is_empty() {
            return Err(self.error("SELECT INTO requires a select list"));
        }
        self.index = into_index + 1;
        let strict = self.eat_word("strict");
        let into = self.parse_into_targets(SELECT_TAIL_WORDS)?;
        if into.targets.is_empty() {
            return Err(self.error("INTO requires at least one target"));
        }
        let (tail, _) = if self.check_punct(Punct::Semicolon) {
            (String::new(), Span::empty(self.position()))
        } else {
            self.collect_until(&[], true)?
        };
        self.expect_semicolon()?;
        let sql = if tail.is_empty() {
            format!("SELECT {list_text}")
        } else {
            format!("SELECT {list_text} {tail}")
        };
        let statements = self.parse_sql_text(&sql, start)?;
        let statement = statements
            .first()
            .ok_or_else(|| self.error("expected query"))?;
        let columns = select_columns(statement);
        Ok(Stmt::Sql(SqlStmt {
            sql,
            into: Some(into),
            strict,
            columns,
            span: Span::new(start, self.tokens[self.index - 1].span.end),
        }))
    }

    /// Parses `text` as one or more SQL statements, mapping positions back to
    /// the function source.
    fn parse_sql_text(&self, text: &str, offset: usize) -> Result<Vec<Statement>> {
        parse_sql(text).map_err(|error| {
            PlpgsqlError::syntax(
                format!("{} at or near \"{}\"", error.message, error.near),
                offset + error.position,
            )
        })
    }

    fn parse_query_source(&mut self, terminators: &[&str]) -> Result<Query> {
        if self.eat_word("execute") {
            let mut stops: Vec<&str> = vec!["using"];
            stops.extend_from_slice(terminators);
            let sql = self.parse_expr_until(&stops, false, false)?;
            let mut using = Vec::new();
            if self.eat_word("using") {
                loop {
                    using.push(self.parse_expr_until(terminators, true, false)?);
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
            }
            return Ok(Query::Dynamic { sql, using });
        }
        let (text, span) = self.collect_until(terminators, true)?;
        let statements = self.parse_sql_text(&text, span.start)?;
        let statement = statements
            .first()
            .ok_or_else(|| self.error("expected query"))?;
        Ok(Query::Static {
            sql: text,
            columns: select_columns(statement),
        })
    }

    /// Collects tokens until a terminator, returning their source text.
    fn collect_until(
        &mut self,
        stop_words: &[&str],
        stop_semicolon: bool,
    ) -> Result<(String, Span)> {
        let start = self.index;
        let mut depth = 0i32;
        let mut case_depth = 0i32;
        while !self.at_eof() {
            let token = self.peek().clone();
            if depth == 0 && case_depth == 0 {
                if stop_semicolon && matches!(token.kind, TokenKind::Punct(Punct::Semicolon)) {
                    break;
                }
                if let Some(word) = Self::token_word(&token) {
                    if stop_words.contains(&word.as_str()) {
                        break;
                    }
                    if word == "case" {
                        case_depth += 1;
                    } else if word == "end" && case_depth > 0 {
                        case_depth -= 1;
                    }
                }
            }
            match token.kind {
                TokenKind::Punct(Punct::LeftParen | Punct::LeftBracket) => depth += 1,
                TokenKind::Punct(Punct::RightParen | Punct::RightBracket) => depth -= 1,
                _ => {}
            }
            self.advance();
        }
        if self.index == start {
            return Err(self.error("expected SQL text"));
        }
        let span = Span::new(
            self.tokens[start].span.start,
            self.tokens[self.index - 1].span.end,
        );
        Ok((self.source[span.start..span.end].to_owned(), span))
    }

    // -- expressions -------------------------------------------------------

    fn expr_until(&mut self, stops: &[&str]) -> Result<Expr> {
        self.parse_expr_until(stops, false, false)
    }

    fn parse_expr_until(
        &mut self,
        stops: &[&str],
        stop_comma: bool,
        stop_dots: bool,
    ) -> Result<Expr> {
        self.parse_expr_with(stops, stop_comma, stop_dots, false)
    }

    fn parse_expr_with(
        &mut self,
        stops: &[&str],
        stop_comma: bool,
        stop_dots: bool,
        stop_paren: bool,
    ) -> Result<Expr> {
        let start = self.index;
        let start_pos = self.peek().span.start;
        let mut depth = 0i32;
        let mut case_depth = 0i32;
        while !self.at_eof() {
            let token = self.peek().clone();
            if depth == 0 && case_depth == 0 {
                if matches!(token.kind, TokenKind::Punct(Punct::Semicolon))
                    || (stop_comma && matches!(token.kind, TokenKind::Punct(Punct::Comma)))
                    || (stop_paren && matches!(token.kind, TokenKind::Punct(Punct::RightParen)))
                    || (stop_dots && self.range_dots_ahead())
                {
                    break;
                }
                if let Some(word) = Self::token_word(&token) {
                    if stops.contains(&word.as_str()) {
                        break;
                    }
                    if word == "case" {
                        case_depth += 1;
                    } else if word == "end" && case_depth > 0 {
                        case_depth -= 1;
                    }
                }
            }
            match token.kind {
                TokenKind::Punct(Punct::LeftParen | Punct::LeftBracket) => depth += 1,
                TokenKind::Punct(Punct::RightParen | Punct::RightBracket) => depth -= 1,
                _ => {}
            }
            self.advance();
        }
        if self.index == start {
            return Err(self.error("expected expression"));
        }
        let end = self.tokens[self.index - 1].span.end;
        let text = &self.source[start_pos..end];
        // Pad the SELECT prefix so that every span in the parsed expression
        // stays aligned with the original function source.
        let (wrapped, fallback) = if start_pos >= "SELECT ".len() {
            let mut wrapped = String::from("SELECT");
            wrapped.push_str(&" ".repeat(start_pos - "SELECT".len()));
            wrapped.push_str(text);
            (wrapped, None)
        } else {
            (format!("SELECT {text}"), Some(start_pos))
        };
        let statements = parse_sql(&wrapped).map_err(|error| {
            let position = match fallback {
                Some(offset) => offset + error.position.saturating_sub("SELECT ".len()),
                None => error.position,
            };
            let snippet: String = text.chars().take(60).collect();
            PlpgsqlError::syntax(
                format!(
                    "invalid expression \"{snippet}\": {} at or near \"{}\"",
                    error.message, error.near
                ),
                position.min(end).max(start_pos),
            )
        })?;
        let statement = statements
            .first()
            .ok_or_else(|| self.error("expected expression"))?;
        let Statement::Select(select) = statement else {
            return Err(self.error("expected expression"));
        };
        let SelectBody::Simple(simple) = &select.body else {
            return Err(self.error("expected expression"));
        };
        let item = simple
            .targets
            .first()
            .ok_or_else(|| self.error("expected expression"))?;
        match &item.kind {
            SelectItemKind::Expr(expr) => Ok(expr.clone()),
            SelectItemKind::Wildcard { .. } => Err(self.error("expected expression, found *")),
        }
    }

    /// Returns `true` when the next top-level tokens are `..`.
    fn range_dots_ahead(&self) -> bool {
        self.range_dots_at(0)
    }

    /// Scans the pending `FOR ... IN` clause for top-level `..`.
    fn range_dots_ahead_in_statement(&self) -> bool {
        let mut index = self.index;
        let mut depth = 0i32;
        while index < self.tokens.len() {
            let token = &self.tokens[index];
            if matches!(
                token.kind,
                TokenKind::Eof | TokenKind::Punct(Punct::Semicolon)
            ) {
                return false;
            }
            if depth == 0 {
                if let Some(word) = Self::token_word(token) {
                    if word == "loop" {
                        return false;
                    }
                }
                if self.range_dots_at(index - self.index) {
                    return true;
                }
            }
            match token.kind {
                TokenKind::Punct(Punct::LeftParen | Punct::LeftBracket) => depth += 1,
                TokenKind::Punct(Punct::RightParen | Punct::RightBracket) => depth -= 1,
                _ => {}
            }
            index += 1;
        }
        false
    }

    fn range_dots_at(&self, offset: usize) -> bool {
        match &self.token_at(offset).kind {
            TokenKind::Punct(Punct::Dot) => match &self.token_at(offset + 1).kind {
                TokenKind::Punct(Punct::Dot) => true,
                TokenKind::Number(text) => text.starts_with('.'),
                _ => false,
            },
            TokenKind::Operator(operator) => operator == "..",
            _ => false,
        }
    }

    fn expect_range_dots(&mut self) -> Result<()> {
        if !self.range_dots_at(0) {
            return Err(self.error("expected .."));
        }
        match self.peek().kind.clone() {
            TokenKind::Operator(_) => {
                self.advance();
            }
            TokenKind::Punct(Punct::Dot) => {
                self.advance();
                if matches!(self.peek().kind, TokenKind::Punct(Punct::Dot)) {
                    self.advance();
                } else if let TokenKind::Number(text) = &self.peek().kind {
                    if let Some(stripped) = text.strip_prefix('.') {
                        let stripped = stripped.to_owned();
                        let token = &mut self.tokens[self.index];
                        token.kind = TokenKind::Number(stripped);
                        token.span.start += 1;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Extracts output column names from a parsed statement.
pub(crate) fn select_columns(statement: &Statement) -> Vec<String> {
    let Statement::Select(select) = statement else {
        return Vec::new();
    };
    let SelectBody::Simple(simple) = &select.body else {
        return Vec::new();
    };
    let mut columns = Vec::with_capacity(simple.targets.len());
    for item in &simple.targets {
        match &item.kind {
            SelectItemKind::Expr(expr) => columns.push(
                item.alias
                    .as_ref()
                    .map(|alias| alias.value.clone())
                    .or_else(|| default_expr_name(expr))
                    .unwrap_or_else(|| "?column?".to_owned()),
            ),
            SelectItemKind::Wildcard { .. } => return Vec::new(),
        }
    }
    columns
}

/// Derives a column name from an unaliased expression.
pub(crate) fn default_expr_name(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::ColumnRef(reference) => reference.parts.last().map(|part| part.value.clone()),
        ExprKind::Function(call) => call.name.last().map(|part| part.value.clone()),
        ExprKind::Nested(inner) => default_expr_name(inner),
        _ => None,
    }
}
