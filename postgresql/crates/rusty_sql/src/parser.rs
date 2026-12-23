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

/// Parses zero or more `;`-separated SQL statements.
///
/// # Errors
///
/// Returns a [`ParseError`] for the first lexical or syntactic error, with its
/// byte position in `sql`.
pub fn parse_sql(sql: &str) -> Result<Vec<Statement>, ParseError> {
    let tokens = lex(sql).map_err(|error| ParseError::from_lex(&error, sql))?;
    let mut parser = Parser {
        tokens,
        index: 0,
        prev_end: 0,
    };
    parser.parse_statements()
}

struct Parser {
    tokens: Vec<Token>,
    index: usize,
    prev_end: usize,
}

impl Parser {
    // -- token access ------------------------------------------------------

    fn peek(&self) -> &Token {
        &self.tokens[self.index.min(self.tokens.len() - 1)]
    }

    fn token_at(&self, offset: usize) -> &Token {
        &self.tokens[(self.index + offset).min(self.tokens.len() - 1)]
    }

    fn advance(&mut self) -> Token {
        let token = self.peek().clone();
        self.prev_end = token.span.end;
        if self.index + 1 < self.tokens.len() {
            self.index += 1;
        }
        token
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
            self.advance();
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
        match &self.peek().kind {
            TokenKind::Ident(value) => Some(value.clone()),
            TokenKind::Keyword(keyword) => Some(keyword.as_str().to_ascii_lowercase()),
            _ => None,
        }
    }

    fn check_word(&self, word: &str) -> bool {
        self.peek_word().as_deref() == Some(word)
    }

    fn eat_word(&mut self, word: &str) -> bool {
        if self.check_word(word) {
            self.advance();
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
            self.advance();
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
            self.advance();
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
                self.advance();
                Ok(Ident {
                    value,
                    quoted: false,
                    span: token.span,
                })
            }
            TokenKind::QuotedIdent(value) => {
                self.advance();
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
                self.advance();
                Ok(Ident {
                    value,
                    quoted: false,
                    span: token.span,
                })
            }
            TokenKind::QuotedIdent(value) => {
                self.advance();
                Ok(Ident {
                    value,
                    quoted: true,
                    span: token.span,
                })
            }
            TokenKind::Keyword(keyword) => {
                self.advance();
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
        let mut parts = vec![self.parse_ident()?];
        while self.eat_punct(Punct::Dot) {
            parts.push(self.parse_ident()?);
        }
        Ok(ObjectName {
            parts,
            span: self.span_from(start),
        })
    }

    fn parse_ident_list(&mut self) -> Result<Vec<Ident>, ParseError> {
        let mut items = vec![self.parse_ident()?];
        while self.eat_punct(Punct::Comma) {
            items.push(self.parse_ident()?);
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
                self.advance();
                Ok(value)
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
                self.advance();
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

    fn parse_statement(&mut self) -> Result<Statement, ParseError> {
        let start = self.peek().span.start;
        match self.peek_keyword() {
            Some(Keyword::Select) => Ok(Statement::Select(self.parse_select_stmt()?)),
            Some(Keyword::Insert) => Ok(Statement::Insert(self.parse_insert()?)),
            Some(Keyword::Update) => Ok(Statement::Update(self.parse_update()?)),
            Some(Keyword::Delete) => Ok(Statement::Delete(self.parse_delete()?)),
            Some(Keyword::Merge) => Ok(Statement::Merge(self.parse_merge()?)),
            Some(Keyword::Create) => self.parse_create(start),
            Some(Keyword::Drop) => Ok(Statement::Drop(self.parse_drop(start)?)),
            Some(Keyword::Alter) => Ok(Statement::AlterTable(self.parse_alter_table(start)?)),
            Some(Keyword::Truncate) => Ok(Statement::Truncate(self.parse_truncate(start)?)),
            Some(
                Keyword::Begin
                | Keyword::Commit
                | Keyword::Rollback
                | Keyword::Savepoint
                | Keyword::Release,
            ) => Ok(Statement::Transaction(self.parse_transaction()?)),
            Some(Keyword::Set) => Ok(Statement::Set(self.parse_set()?)),
            Some(Keyword::Show) => Ok(Statement::Show(self.parse_show()?)),
            Some(Keyword::Explain) => Ok(Statement::Explain(self.parse_explain()?)),
            Some(Keyword::Copy) => Ok(Statement::Copy(self.parse_copy()?)),
            Some(Keyword::Prepare) => Ok(Statement::Prepare(self.parse_prepare()?)),
            Some(Keyword::Execute) => Ok(Statement::Execute(self.parse_execute()?)),
            Some(Keyword::Deallocate) => Ok(Statement::Deallocate(self.parse_deallocate()?)),
            Some(Keyword::Vacuum) => Ok(Statement::Vacuum(self.parse_vacuum()?)),
            Some(Keyword::Analyze) => Ok(Statement::Analyze(self.parse_analyze()?)),
            Some(Keyword::Comment) => Ok(Statement::Comment(self.parse_comment()?)),
            Some(Keyword::With) => self.parse_with_statement(),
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
        let mut limit = None;
        let mut offset = None;
        let mut fetch = None;
        loop {
            if self.eat_keyword(Keyword::Limit) {
                if self.eat_keyword(Keyword::All) {
                    limit = None;
                } else {
                    limit = Some(self.parse_expr()?);
                }
            } else if self.eat_keyword(Keyword::Offset) {
                offset = Some(self.parse_expr()?);
                let _ = self.eat_keyword(Keyword::Row) || self.eat_keyword(Keyword::Rows);
            } else if self.check_keyword(Keyword::Fetch) {
                let fetch_start = self.peek().span.start;
                self.advance();
                fetch = Some(Box::new(self.parse_fetch_clause(fetch_start)?));
            } else {
                break;
            }
        }
        let mut locking = Vec::new();
        while self.check_keyword(Keyword::For) {
            locking.push(self.parse_locking_clause()?);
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
            let name = self.parse_ident()?;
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
            Some(Keyword::Select) => {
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
            self.advance();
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
        Ok(SelectBody::Simple(Box::new(self.parse_simple_select()?)))
    }

    fn parse_simple_select(&mut self) -> Result<SimpleSelect, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Select)?;
        let _ = self.eat_keyword(Keyword::All);
        let mut distinct = None;
        if self.check_keyword(Keyword::Distinct) {
            let dstart = self.peek().span.start;
            self.advance();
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
        let targets = self.parse_select_items()?;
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
            self.advance();
            self.advance();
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
            items.push(self.parse_select_item()?);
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
        if !self.is_ident_like(0) {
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
            if self.is_ident_like(offset + 1) {
                offset += 2;
            } else {
                return Ok(None);
            }
        }
        let mut parts = vec![self.parse_ident()?];
        while self.check_punct(Punct::Dot)
            && matches!(
                self.token_at(1).kind,
                TokenKind::Ident(_) | TokenKind::QuotedIdent(_)
            )
        {
            self.advance();
            parts.push(self.parse_ident()?);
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
            return Ok(Some(self.parse_ident()?));
        }
        if self.is_ident_like(0) {
            return Ok(Some(self.parse_ident()?));
        }
        Ok(None)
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
        if self.eat_punct(Punct::LeftParen) {
            let query = self.parse_select_stmt()?;
            self.expect_punct(Punct::RightParen)?;
            let alias = self.parse_optional_table_alias()?;
            Ok(FromRelation::Subquery {
                query: Box::new(query),
                lateral,
                alias,
            })
        } else {
            if lateral {
                return Err(self.syntax_error());
            }
            let name = self.parse_object_name()?;
            let alias = self.parse_optional_table_alias()?;
            Ok(FromRelation::Table { name, alias })
        }
    }

    fn parse_optional_table_alias(&mut self) -> Result<Option<Alias>, ParseError> {
        let has_as = self.eat_keyword(Keyword::As);
        if !has_as && !self.is_ident_like(0) {
            return Ok(None);
        }
        let start = self.peek().span.start;
        let name = self.parse_ident()?;
        let columns = if self.eat_punct(Punct::LeftParen) {
            let columns = self.parse_ident_list()?;
            self.expect_punct(Punct::RightParen)?;
            columns
        } else {
            Vec::new()
        };
        Ok(Some(Alias {
            name,
            columns,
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
            self.advance();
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

    fn parse_comparison(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_like_level()?;
        loop {
            let op = match self.peek_operator().as_deref() {
                Some("=") => BinaryOp::Eq,
                Some("<>" | "!=") => BinaryOp::NotEq,
                Some("<") => BinaryOp::Lt,
                Some("<=") => BinaryOp::LtEq,
                Some(">") => BinaryOp::Gt,
                Some(">=") => BinaryOp::GtEq,
                _ => break,
            };
            let start = expr.span.start;
            self.advance();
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
        self.advance();
        Some(quantifier)
    }

    fn parse_any_all_right(&mut self) -> Result<AnyAllRight, ParseError> {
        self.expect_punct(Punct::LeftParen)?;
        let right = if self.check_keyword(Keyword::Select) {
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
                self.advance();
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
                if self.check_keyword(Keyword::Select) {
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
            } else if self.eat_keyword(Keyword::Like) || self.eat_keyword(Keyword::Ilike) || {
                let similar = self.eat_keyword(Keyword::Similar);
                if similar {
                    self.expect_keyword(Keyword::To)?;
                }
                similar
            } {
                let case_insensitive = matches!(
                    &self.tokens[self.index.saturating_sub(1)].kind,
                    TokenKind::Keyword(Keyword::Ilike)
                );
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
                        negated,
                    },
                    span: self.span_from(start),
                };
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
            self.advance();
            let right = self.parse_additive()?;
            expr = Self::binary(op, expr, right, self.span_from(start));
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
            let right = self.parse_multiplicative()?;
            expr = Self::binary(op, expr, right, self.span_from(start));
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
            let right = self.parse_exponent()?;
            expr = Self::binary(op, expr, right, self.span_from(start));
        }
        Ok(expr)
    }

    fn parse_exponent(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_unary()?;
        while self.eat_operator("^") {
            let start = expr.span.start;
            let right = self.parse_unary()?;
            expr = Self::binary(BinaryOp::Exp, expr, right, self.span_from(start));
        }
        Ok(expr)
    }

    fn parse_unary(&mut self) -> Result<Expr, ParseError> {
        let op = if self.check_operator("+") {
            Some(UnaryOp::Plus)
        } else if self.check_operator("-") {
            Some(UnaryOp::Minus)
        } else {
            None
        };
        if let Some(op) = op {
            let start = self.peek().span.start;
            self.advance();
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
        let mut expr = self.parse_primary()?;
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
                let field = self.parse_ident()?;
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
            TokenKind::Number(text) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Number(text)),
                    span: token.span,
                })
            }
            TokenKind::String(value) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::String(value)),
                    span: token.span,
                })
            }
            TokenKind::Parameter(index) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Parameter(index),
                    span: token.span,
                })
            }
            TokenKind::UnicodeString(raw) => {
                self.advance();
                self.parse_unicode_string(raw, token.span)
            }
            TokenKind::BitString(value) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::BitString(value)),
                    span: token.span,
                })
            }
            TokenKind::HexString(value) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::HexString(value)),
                    span: token.span,
                })
            }
            TokenKind::Keyword(Keyword::True) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Boolean(true)),
                    span: token.span,
                })
            }
            TokenKind::Keyword(Keyword::False) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Boolean(false)),
                    span: token.span,
                })
            }
            TokenKind::Keyword(Keyword::Null) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Null),
                    span: token.span,
                })
            }
            TokenKind::Keyword(Keyword::Default) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Default,
                    span: token.span,
                })
            }
            TokenKind::Keyword(Keyword::Case) => self.parse_case(),
            TokenKind::Keyword(Keyword::Cast) => {
                self.advance();
                self.expect_punct(Punct::LeftParen)?;
                let expr = self.parse_expr()?;
                self.expect_keyword(Keyword::As)?;
                let type_name = self.parse_type_name()?;
                self.expect_punct(Punct::RightParen)?;
                Ok(Expr {
                    kind: ExprKind::Cast {
                        expr: Box::new(expr),
                        type_name,
                    },
                    span: self.span_from(start),
                })
            }
            TokenKind::Keyword(Keyword::Coalesce) => {
                self.advance();
                let args = self.parse_parenthesized_expr_list()?;
                Ok(Expr {
                    kind: ExprKind::Coalesce(args),
                    span: self.span_from(start),
                })
            }
            TokenKind::Keyword(Keyword::NullIf) => {
                self.advance();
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
                self.advance();
                let args = self.parse_parenthesized_expr_list()?;
                Ok(Expr {
                    kind: ExprKind::Greatest(args),
                    span: self.span_from(start),
                })
            }
            TokenKind::Keyword(Keyword::Least) => {
                self.advance();
                let args = self.parse_parenthesized_expr_list()?;
                Ok(Expr {
                    kind: ExprKind::Least(args),
                    span: self.span_from(start),
                })
            }
            TokenKind::Keyword(Keyword::Array) => self.parse_array_constructor(),
            TokenKind::Keyword(Keyword::Row) => {
                self.advance();
                let items = self.parse_parenthesized_expr_list()?;
                Ok(Expr {
                    kind: ExprKind::Row(items),
                    span: self.span_from(start),
                })
            }
            TokenKind::Keyword(Keyword::Exists) => {
                self.advance();
                self.expect_punct(Punct::LeftParen)?;
                let query = self.parse_select_stmt()?;
                self.expect_punct(Punct::RightParen)?;
                Ok(Expr {
                    kind: ExprKind::Exists(Box::new(query)),
                    span: self.span_from(start),
                })
            }
            TokenKind::Punct(Punct::LeftParen) => self.parse_parenthesized_expr(),
            TokenKind::Ident(ref word) if word == "interval" && self.starts_interval_literal() => {
                self.parse_interval_literal()
            }
            TokenKind::Ident(ref word)
                if matches!(word.as_str(), "date" | "time" | "timestamp" | "jsonpath")
                    && self.starts_typed_literal() =>
            {
                self.parse_typed_literal()
            }
            TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => self.parse_identifier_expr(),
            _ => Err(self.syntax_error()),
        }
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
        self.advance();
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
                    self.advance();
                }
                TokenKind::Keyword(Keyword::To) => {
                    fields.push("TO".to_string());
                    self.advance();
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
        match self.peek().kind {
            TokenKind::Ident(ref word) if word == "date" || word == "jsonpath" => {
                matches!(self.token_at(1).kind, TokenKind::String(_))
            }
            TokenKind::Ident(ref word) if word == "time" || word == "timestamp" => {
                matches!(self.token_at(1).kind, TokenKind::String(_))
                    || (matches!(
                        self.token_at(1).kind,
                        TokenKind::Keyword(Keyword::With | Keyword::Without)
                    ) && matches!(&self.token_at(2).kind, TokenKind::Ident(word) if word == "time")
                        && matches!(self.token_at(3).kind, TokenKind::Keyword(Keyword::Zone))
                        && matches!(self.token_at(4).kind, TokenKind::String(_)))
            }
            _ => false,
        }
    }

    fn parse_typed_literal(&mut self) -> Result<Expr, ParseError> {
        let start = self.peek().span.start;
        let first = self.parse_ident()?;
        let mut words = vec![first.value];
        if matches!(self.peek_keyword(), Some(Keyword::With | Keyword::Without))
            && matches!(&self.token_at(1).kind, TokenKind::Ident(word) if word == "time")
            && matches!(self.token_at(2).kind, TokenKind::Keyword(Keyword::Zone))
        {
            let keyword = self.peek_keyword().unwrap_or(Keyword::With);
            self.advance();
            words.push(keyword.as_str().to_ascii_lowercase());
            words.push(self.parse_ident()?.value);
            self.expect_keyword(Keyword::Zone)?;
            words.push("zone".to_string());
        }
        let type_span = self.span_from(start);
        let value = self.parse_string()?;
        Ok(Expr {
            kind: ExprKind::TypedLiteral(TypedLiteral {
                type_name: TypeName {
                    words,
                    modifiers: Vec::new(),
                    array_dims: Vec::new(),
                    span: type_span,
                },
                value,
                span: self.span_from(start),
            }),
            span: self.span_from(start),
        })
    }

    fn parse_unicode_string(&mut self, raw: String, span: Span) -> Result<Expr, ParseError> {
        let escape = if matches!(&self.peek().kind, TokenKind::Ident(word) if word == "uescape") {
            self.advance();
            let text = self.parse_string()?;
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None)
                    if !c.is_ascii_hexdigit() && c != '+' && c != '\'' && !c.is_whitespace() =>
                {
                    c
                }
                _ => {
                    return Err(ParseError::new(
                        "invalid Unicode escape character",
                        span.start,
                        "UESCAPE",
                    ));
                }
            }
        } else {
            '\\'
        };
        let decoded = decode_unicode_escapes(&raw, escape)
            .map_err(|message| ParseError::new(message, span.start, format!("U&'{raw}'")))?;
        Ok(Expr {
            kind: ExprKind::Literal(Literal::String(decoded)),
            span,
        })
    }

    fn parse_parenthesized_expr_list(&mut self) -> Result<Vec<Expr>, ParseError> {
        self.expect_punct(Punct::LeftParen)?;
        let mut items = Vec::new();
        if !self.check_punct(Punct::RightParen) {
            loop {
                items.push(self.parse_expr()?);
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
        }
        self.expect_punct(Punct::RightParen)?;
        Ok(items)
    }

    fn parse_parenthesized_expr(&mut self) -> Result<Expr, ParseError> {
        let start = self.peek().span.start;
        self.expect_punct(Punct::LeftParen)?;
        if self.check_keyword(Keyword::Select) {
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
        let mut parts = vec![self.parse_ident()?];
        while self.check_punct(Punct::Dot) && self.is_ident_like(1) {
            self.advance();
            parts.push(self.parse_ident()?);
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

    fn parse_function_call(&mut self, name: ObjectName, start: usize) -> Result<Expr, ParseError> {
        if name.parts.len() == 1 {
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
        let mut distinct = false;
        let mut star = false;
        let mut args = Vec::new();
        let mut order_by = Vec::new();
        if self.eat_keyword(Keyword::Distinct) {
            distinct = true;
        }
        if self.check_operator("*")
            && matches!(self.token_at(1).kind, TokenKind::Punct(Punct::RightParen))
        {
            self.advance();
            star = true;
        } else if !self.check_punct(Punct::RightParen) {
            loop {
                args.push(FunctionArg::Expr(self.parse_expr()?));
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
                order_by,
                filter,
                over,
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
                self.advance();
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
            self.advance();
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
            self.advance();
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
        let start = self.peek().span.start;
        let mut words = Vec::new();
        match self.peek().kind {
            TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => {
                words.push(self.parse_ident()?.value);
            }
            _ => return Err(self.syntax_error()),
        }
        let mut modifiers = Vec::new();
        loop {
            if modifiers.is_empty() && self.check_punct(Punct::LeftParen) {
                modifiers = self.parse_type_modifiers()?;
                continue;
            }
            match self.peek().kind {
                TokenKind::Ident(_) | TokenKind::QuotedIdent(_) => {
                    words.push(self.parse_ident()?.value);
                }
                TokenKind::Keyword(Keyword::With | Keyword::Without | Keyword::Zone) => {
                    let keyword = self.peek_keyword().unwrap_or(Keyword::With);
                    self.advance();
                    words.push(keyword.as_str().to_ascii_lowercase());
                }
                _ => break,
            }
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
            words,
            modifiers,
            array_dims,
            span: self.span_from(start),
        })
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
        let columns = if self.check_punct(Punct::LeftParen)
            && !matches!(self.token_at(1).kind, TokenKind::Keyword(Keyword::Select))
        {
            self.advance();
            let columns = self.parse_ident_list()?;
            self.expect_punct(Punct::RightParen)?;
            columns
        } else {
            Vec::new()
        };
        let overriding = self.parse_overriding_opt()?;
        let source = if self.eat_keyword(Keyword::Values) {
            let mut rows = Vec::new();
            loop {
                self.expect_punct(Punct::LeftParen)?;
                let mut row = Vec::new();
                if !self.check_punct(Punct::RightParen) {
                    loop {
                        row.push(self.parse_expr()?);
                        if !self.eat_punct(Punct::Comma) {
                            break;
                        }
                    }
                }
                self.expect_punct(Punct::RightParen)?;
                rows.push(row);
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            InsertSource::Values(rows)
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
            columns,
            overriding,
            source,
            on_conflict,
            returning,
            span: self.span_from(start),
        })
    }

    fn parse_on_conflict(&mut self) -> Result<Option<OnConflict>, ParseError> {
        if !self.check_keyword(Keyword::On) {
            return Ok(None);
        }
        let start = self.peek().span.start;
        self.advance();
        self.expect_keyword(Keyword::Conflict)?;
        let target = if self.eat_punct(Punct::LeftParen) {
            let columns = self.parse_ident_list()?;
            self.expect_punct(Punct::RightParen)?;
            Some(ConflictTarget::Columns(columns))
        } else if self.eat_keyword(Keyword::On) {
            self.expect_keyword(Keyword::Constraint)?;
            Some(ConflictTarget::Constraint(self.parse_ident()?))
        } else {
            None
        };
        if self.eat_keyword(Keyword::Where) {
            let _ = self.parse_expr()?;
        }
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
            action,
            span: self.span_from(start),
        }))
    }

    fn parse_assignments(&mut self) -> Result<Vec<Assignment>, ParseError> {
        let mut assignments = Vec::new();
        loop {
            let start = self.peek().span.start;
            let mut target = vec![self.parse_ident()?];
            while self.eat_punct(Punct::Dot) {
                target.push(self.parse_ident()?);
            }
            if !self.eat_operator("=") {
                return Err(self.syntax_error());
            }
            let value = self.parse_expr()?;
            assignments.push(Assignment {
                target,
                value,
                span: self.span_from(start),
            });
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        Ok(assignments)
    }

    fn parse_update(&mut self) -> Result<UpdateStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Update)?;
        let _ = self.eat_keyword(Keyword::Only);
        let table = self.parse_object_name()?;
        let alias = self.parse_optional_alias()?;
        self.expect_keyword(Keyword::Set)?;
        let assignments = self.parse_assignments()?;
        let from = if self.eat_keyword(Keyword::From) {
            self.parse_from_list()?
        } else {
            Vec::new()
        };
        let selection = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.eat_keyword(Keyword::Returning) {
            self.parse_select_items()?
        } else {
            Vec::new()
        };
        Ok(UpdateStmt {
            with: None,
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
        let table = self.parse_object_name()?;
        let alias = self.parse_optional_alias()?;
        let using = if self.eat_keyword(Keyword::Using) {
            self.parse_from_list()?
        } else {
            Vec::new()
        };
        let selection = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.eat_keyword(Keyword::Returning) {
            self.parse_select_items()?
        } else {
            Vec::new()
        };
        Ok(DeleteStmt {
            with: None,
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
        let temporary = self.eat_keyword(Keyword::Temp) || self.eat_keyword(Keyword::Temporary);
        let unique = self.eat_keyword(Keyword::Unique);
        if self.eat_keyword(Keyword::Table) {
            Ok(Statement::CreateTable(
                self.parse_create_table(start, temporary)?,
            ))
        } else if self.eat_keyword(Keyword::Index) {
            Ok(Statement::CreateIndex(
                self.parse_create_index(start, unique)?,
            ))
        } else {
            Err(self.syntax_error())
        }
    }

    fn parse_create_table(
        &mut self,
        start: usize,
        temporary: bool,
    ) -> Result<CreateTableStmt, ParseError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_object_name()?;
        self.expect_punct(Punct::LeftParen)?;
        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        if !self.check_punct(Punct::RightParen) {
            loop {
                if self.starts_table_constraint() {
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
        let mut using = None;
        let mut storage_parameters = Vec::new();
        let mut tablespace = None;
        let mut partition_by = None;
        loop {
            if self.eat_keyword(Keyword::Using) {
                using = Some(self.parse_ident()?);
            } else if self.check_keyword(Keyword::With)
                && matches!(self.token_at(1).kind, TokenKind::Punct(Punct::LeftParen))
            {
                self.advance();
                self.advance();
                if !self.check_punct(Punct::RightParen) {
                    loop {
                        let parameter_start = self.peek().span.start;
                        let name = self.parse_ident()?;
                        let _ = self.eat_operator("=");
                        let value = self.parse_loose_value()?;
                        storage_parameters.push(StorageParameter {
                            name,
                            value,
                            span: self.span_from(parameter_start),
                        });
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
            } else {
                break;
            }
        }
        Ok(CreateTableStmt {
            name,
            if_not_exists,
            temporary,
            columns,
            constraints,
            using,
            storage_parameters,
            tablespace,
            partition_by,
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
            Some(Keyword::Foreign) => {
                matches!(self.token_at(1).kind, TokenKind::Keyword(Keyword::Key))
            }
            _ => false,
        }
    }

    fn parse_column_def(&mut self) -> Result<ColumnDef, ParseError> {
        let start = self.peek().span.start;
        let name = self.parse_ident()?;
        let type_name = self.parse_type_name()?;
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
        matches!(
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
        let kind = if self.eat_keyword(Keyword::Not) {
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
        Ok(ColumnConstraint {
            name,
            kind,
            span: self.span_from(start),
        })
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
        while self.eat_keyword(Keyword::On) {
            if self.eat_keyword(Keyword::Delete) {
                on_delete = Some(self.parse_reference_action()?);
            } else if self.eat_keyword(Keyword::Update) {
                on_update = Some(self.parse_reference_action()?);
            } else {
                return Err(self.syntax_error());
            }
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

    fn parse_table_constraint(&mut self) -> Result<TableConstraint, ParseError> {
        let start = self.peek().span.start;
        let name = if self.eat_keyword(Keyword::Constraint) {
            Some(self.parse_ident()?)
        } else {
            None
        };
        let kind = if self.eat_keyword(Keyword::Primary) {
            self.expect_keyword(Keyword::Key)?;
            self.expect_punct(Punct::LeftParen)?;
            let columns = self.parse_ident_list()?;
            self.expect_punct(Punct::RightParen)?;
            TableConstraintKind::PrimaryKey(columns)
        } else if self.eat_keyword(Keyword::Unique) {
            self.expect_punct(Punct::LeftParen)?;
            let columns = self.parse_ident_list()?;
            self.expect_punct(Punct::RightParen)?;
            TableConstraintKind::Unique(columns)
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
        } else {
            return Err(self.syntax_error());
        };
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
        let table = self.parse_object_name()?;
        let method = if self.eat_keyword(Keyword::Using) {
            Some(self.parse_ident()?)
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
            let order = self.parse_sort_order();
            let nulls = self.parse_nulls_order()?;
            columns.push(IndexColumn {
                expr,
                collate,
                order,
                nulls,
                span: self.span_from(column_start),
            });
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_punct(Punct::RightParen)?;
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
            table,
            method,
            columns,
            where_clause,
            span: self.span_from(start),
        })
    }

    fn parse_drop(&mut self, start: usize) -> Result<DropStmt, ParseError> {
        self.expect_keyword(Keyword::Drop)?;
        let object_type = match self.peek_keyword() {
            Some(Keyword::Table) => DropObjectType::Table,
            Some(Keyword::Index) => DropObjectType::Index,
            Some(Keyword::View) => DropObjectType::View,
            Some(Keyword::Sequence) => DropObjectType::Sequence,
            Some(Keyword::Schema) => DropObjectType::Schema,
            Some(Keyword::Database) => DropObjectType::Database,
            Some(Keyword::Type) => DropObjectType::Type,
            Some(Keyword::Function) => DropObjectType::Function,
            _ => return Err(self.syntax_error()),
        };
        self.advance();
        let if_exists = self.parse_if_exists()?;
        let mut names = vec![self.parse_object_name()?];
        while self.eat_punct(Punct::Comma) {
            names.push(self.parse_object_name()?);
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
            span: self.span_from(start),
        })
    }

    fn parse_alter_table(&mut self, start: usize) -> Result<AlterTableStmt, ParseError> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_keyword(Keyword::Table)?;
        let if_exists = self.parse_if_exists()?;
        let only = self.eat_keyword(Keyword::Only);
        let table = self.parse_object_name()?;
        let mut actions = Vec::new();
        loop {
            let action = if self.eat_keyword(Keyword::Add) {
                let _ = self.eat_keyword(Keyword::Column);
                let if_not_exists = self.parse_if_not_exists()?;
                let column = self.parse_column_def()?;
                AlterTableAction::AddColumn {
                    if_not_exists,
                    column,
                }
            } else if self.eat_keyword(Keyword::Drop) {
                let _ = self.eat_keyword(Keyword::Column);
                let if_exists = self.parse_if_exists()?;
                let name = self.parse_ident()?;
                let _ = self.eat_keyword(Keyword::Cascade);
                let _ = self.eat_keyword(Keyword::Restrict);
                AlterTableAction::DropColumn { if_exists, name }
            } else if self.eat_keyword(Keyword::Rename) {
                if self.eat_keyword(Keyword::To) {
                    AlterTableAction::RenameTable(self.parse_ident()?)
                } else {
                    let _ = self.eat_keyword(Keyword::Column);
                    let old = self.parse_ident()?;
                    self.expect_keyword(Keyword::To)?;
                    let new = self.parse_ident()?;
                    AlterTableAction::RenameColumn { old, new }
                }
            } else {
                return Err(self.syntax_error());
            };
            actions.push(action);
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        Ok(AlterTableStmt {
            if_exists,
            only,
            table,
            actions,
            span: self.span_from(start),
        })
    }

    fn parse_truncate(&mut self, start: usize) -> Result<TruncateStmt, ParseError> {
        self.expect_keyword(Keyword::Truncate)?;
        let _ = self.eat_keyword(Keyword::Table);
        let mut tables = vec![self.parse_object_name()?];
        while self.eat_punct(Punct::Comma) {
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
            restart_identity,
            cascade,
            span: self.span_from(start),
        })
    }

    // -- transactions and settings ----------------------------------------

    fn parse_transaction(&mut self) -> Result<TransactionStmt, ParseError> {
        let start = self.peek().span.start;
        let Some(keyword) = self.peek_keyword() else {
            return Err(self.syntax_error());
        };
        self.advance();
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
            Keyword::Commit => {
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
        let local = if self.eat_keyword(Keyword::Local) {
            true
        } else {
            let _ = self.eat_keyword(Keyword::Session);
            false
        };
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
                    self.advance();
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
        if self.check_keyword(Keyword::On) {
            let token = self.advance();
            return Ok(Expr {
                kind: ExprKind::ColumnRef(ColumnRef {
                    parts: vec![Ident {
                        value: "on".to_string(),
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
                        self.advance();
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
        self.advance();
        Ok((name, token.span))
    }

    fn parse_option_value(&mut self) -> Option<String> {
        let value = match &self.peek().kind {
            TokenKind::Ident(value) | TokenKind::QuotedIdent(value) => value.clone(),
            TokenKind::Keyword(keyword) => keyword.as_str().to_ascii_lowercase(),
            TokenKind::String(value) => value.clone(),
            TokenKind::Number(value) => value.clone(),
            TokenKind::Operator(op) if op == "=" => {
                self.advance();
                return self.parse_option_value();
            }
            _ => return None,
        };
        self.advance();
        Some(value)
    }

    fn parse_copy(&mut self) -> Result<CopyStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Copy)?;
        let (table, query, columns) = if self.eat_punct(Punct::LeftParen) {
            let query = self.parse_select_stmt()?;
            self.expect_punct(Punct::RightParen)?;
            (None, Some(Box::new(query)), Vec::new())
        } else {
            let table = self.parse_object_name()?;
            let columns = if self.eat_punct(Punct::LeftParen) {
                let columns = self.parse_ident_list()?;
                self.expect_punct(Punct::RightParen)?;
                columns
            } else {
                Vec::new()
            };
            (Some(table), None, columns)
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
        Ok(CopyStmt {
            table,
            columns,
            query,
            direction,
            target,
            options,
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
            while !self.at_end() {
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
            self.advance();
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
        self.advance();
        Some(value)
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

    fn parse_comment(&mut self) -> Result<CommentStmt, ParseError> {
        let start = self.peek().span.start;
        self.expect_keyword(Keyword::Comment)?;
        self.expect_keyword(Keyword::On)?;
        let (object_type, _) = self.parse_option_name()?;
        let object_start = self.peek().span.start;
        let mut parts = vec![self.parse_word_ident()?];
        while self.eat_punct(Punct::Dot) {
            parts.push(self.parse_word_ident()?);
        }
        let object = ObjectName {
            parts,
            span: self.span_from(object_start),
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
            comment,
            span: self.span_from(start),
        })
    }
}

fn option_enabled(value: Option<&str>) -> bool {
    match value {
        Some(value) => !matches!(value, "false" | "off" | "0" | "no"),
        None => true,
    }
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
        } else if next == '+' {
            index += 1;
            let code = read_hex(&chars, &mut index, 6)?;
            out.push(
                char::from_u32(code).ok_or_else(|| "invalid Unicode escape value".to_string())?,
            );
        } else {
            let code = read_hex(&chars, &mut index, 4)?;
            out.push(
                char::from_u32(code).ok_or_else(|| "invalid Unicode escape value".to_string())?,
            );
        }
    }
    Ok(out)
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
