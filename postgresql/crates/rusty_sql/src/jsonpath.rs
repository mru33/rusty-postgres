//! A tokenizer and parser for PostgreSQL `jsonpath` expressions.
//!
//! [`parse_jsonpath`] turns the text of a `jsonpath` value (for example
//! `'$.a[*] ? (@ > 2)'`) into a small [`JsonPath`] tree. The optional leading
//! `strict` or `lax` mode word is recorded in [`JsonPath::mode`]; the default
//! is [`JsonPathMode::Lax`].
//!
//! Errors are reported as [`JsonPathError`] with a byte offset into the path
//! text, and the parser never panics on arbitrary input.

use std::fmt;

use crate::span::Span;

/// The evaluation mode of a JSON path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonPathMode {
    /// `lax` mode (the default): structural errors are silently dropped.
    Lax,
    /// `strict` mode: structural errors raise.
    Strict,
}

/// A parsed JSON path.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonPath {
    /// The evaluation mode.
    pub mode: JsonPathMode,
    /// The path expression.
    pub expr: JsonPathExpr,
    /// Source span in the path text.
    pub span: Span,
}

/// A JSON path expression.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonPathExpr {
    /// The root item, `$`.
    Root,
    /// The current item, `@`.
    Current,
    /// A literal used inside a filter.
    Literal(JsonPathLiteral),
    /// Object member access, for example `$.a`.
    Member {
        /// The path the member is selected from.
        base: Box<JsonPathExpr>,
        /// The member key.
        key: String,
        /// Whether this was reached through `.**`.
        recursive: bool,
    },
    /// Object wildcard, `.*`.
    Wildcard {
        /// The path the wildcard is applied to.
        base: Box<JsonPathExpr>,
    },
    /// Array subscript or slice, for example `[0]`, `[*]` or `[1 to 3]`.
    ArrayIndex {
        /// The path the subscript is applied to.
        base: Box<JsonPathExpr>,
        /// The selector.
        selector: ArraySelector,
    },
    /// A filter predicate, `? (...)`.
    Filter {
        /// The filtered path.
        base: Box<JsonPathExpr>,
        /// The predicate.
        predicate: Box<JsonPathExpr>,
    },
    /// A binary operator.
    Binary {
        /// The operator.
        op: JsonPathBinaryOp,
        /// Left operand.
        left: Box<JsonPathExpr>,
        /// Right operand.
        right: Box<JsonPathExpr>,
    },
    /// A prefix operator.
    Unary {
        /// The operator.
        op: JsonPathUnaryOp,
        /// The operand.
        expr: Box<JsonPathExpr>,
    },
    /// A function call such as `exists(@.a)`.
    Function {
        /// Function name.
        name: String,
        /// Arguments.
        args: Vec<JsonPathExpr>,
    },
}

/// A literal inside a JSON path filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonPathLiteral {
    /// An integer literal.
    Number(i64),
    /// A quoted string literal.
    String(String),
    /// `true`
    True,
    /// `false`
    False,
    /// `null`
    Null,
}

/// An array selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArraySelector {
    /// A single index, `[n]`.
    Index(i64),
    /// `[last]`.
    Last,
    /// A range, `[start to end]`.
    Range {
        /// Optional start index.
        start: Option<i64>,
        /// Optional end index.
        end: Option<i64>,
    },
    /// `[*]`.
    Wildcard,
}

/// A binary JSON path operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonPathBinaryOp {
    /// `||`
    Or,
    /// `&&`
    And,
    /// `==`
    Eq,
    /// `!=`
    NotEq,
    /// `<`
    Lt,
    /// `<=`
    LtEq,
    /// `>`
    Gt,
    /// `>=`
    GtEq,
    /// `+`
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `/`
    Div,
    /// `%`
    Mod,
}

/// A prefix JSON path operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonPathUnaryOp {
    /// `!`
    Not,
    /// `-`
    Minus,
}

/// A JSON path syntax error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonPathError {
    /// Human-readable description.
    pub message: String,
    /// Byte offset into the path text.
    pub position: usize,
}

impl JsonPathError {
    /// Creates a new error.
    #[must_use]
    pub fn new(message: impl Into<String>, position: usize) -> Self {
        Self {
            message: message.into(),
            position,
        }
    }
}

impl fmt::Display for JsonPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at byte {}", self.message, self.position)
    }
}

impl std::error::Error for JsonPathError {}

/// Parses a JSON path expression.
///
/// # Errors
///
/// Returns a [`JsonPathError`] with the byte offset of the first problem.
pub fn parse_jsonpath(input: &str) -> Result<JsonPath, JsonPathError> {
    let tokens = tokenize(input)?;
    let mut parser = JsonPathParser { tokens, index: 0 };
    parser.parse_path()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum JsonTokenKind {
    Dollar,
    At,
    Dot,
    Star,
    LBracket,
    RBracket,
    LParen,
    RParen,
    Question,
    Comma,
    Number(i64),
    String(String),
    Ident(String),
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    AndAnd,
    OrOr,
    Bang,
    Plus,
    Minus,
    Slash,
    Percent,
    Eof,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct JsonToken {
    kind: JsonTokenKind,
    span: Span,
}

fn tokenize(input: &str) -> Result<Vec<JsonToken>, JsonPathError> {
    let mut lexer = JsonPathLexer { input, pos: 0 };
    let mut tokens = Vec::new();
    loop {
        let token = lexer.next_token()?;
        let done = token.kind == JsonTokenKind::Eof;
        tokens.push(token);
        if done {
            return Ok(tokens);
        }
    }
}

struct JsonPathLexer<'a> {
    input: &'a str,
    pos: usize,
}

impl JsonPathLexer<'_> {
    fn peek(&self) -> Option<char> {
        self.input[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn token(&self, kind: JsonTokenKind, start: usize) -> JsonToken {
        JsonToken {
            kind,
            span: Span::new(start, self.pos),
        }
    }

    fn next_token(&mut self) -> Result<JsonToken, JsonPathError> {
        while self.peek().is_some_and(char::is_whitespace) {
            self.bump();
        }
        let start = self.pos;
        let Some(c) = self.peek() else {
            return Ok(self.token(JsonTokenKind::Eof, start));
        };
        let kind = match c {
            '$' => {
                self.bump();
                JsonTokenKind::Dollar
            }
            '@' => {
                self.bump();
                JsonTokenKind::At
            }
            '.' => {
                self.bump();
                JsonTokenKind::Dot
            }
            '*' => {
                self.bump();
                JsonTokenKind::Star
            }
            '[' => {
                self.bump();
                JsonTokenKind::LBracket
            }
            ']' => {
                self.bump();
                JsonTokenKind::RBracket
            }
            '(' => {
                self.bump();
                JsonTokenKind::LParen
            }
            ')' => {
                self.bump();
                JsonTokenKind::RParen
            }
            '?' => {
                self.bump();
                JsonTokenKind::Question
            }
            ',' => {
                self.bump();
                JsonTokenKind::Comma
            }
            '+' => {
                self.bump();
                JsonTokenKind::Plus
            }
            '-' => {
                self.bump();
                JsonTokenKind::Minus
            }
            '/' => {
                self.bump();
                JsonTokenKind::Slash
            }
            '%' => {
                self.bump();
                JsonTokenKind::Percent
            }
            '&' => {
                self.bump();
                if self.bump() != Some('&') {
                    return Err(JsonPathError::new("expected &&", start));
                }
                JsonTokenKind::AndAnd
            }
            '|' => {
                self.bump();
                if self.bump() != Some('|') {
                    return Err(JsonPathError::new("expected ||", start));
                }
                JsonTokenKind::OrOr
            }
            '!' => {
                self.bump();
                if self.peek() == Some('=') {
                    self.bump();
                    JsonTokenKind::NotEq
                } else {
                    JsonTokenKind::Bang
                }
            }
            '=' => {
                self.bump();
                let _ = self.bump();
                JsonTokenKind::Eq
            }
            '<' => {
                self.bump();
                if self.peek() == Some('=') {
                    self.bump();
                    JsonTokenKind::LtEq
                } else if self.peek() == Some('>') {
                    self.bump();
                    JsonTokenKind::NotEq
                } else {
                    JsonTokenKind::Lt
                }
            }
            '>' => {
                self.bump();
                if self.peek() == Some('=') {
                    self.bump();
                    JsonTokenKind::GtEq
                } else {
                    JsonTokenKind::Gt
                }
            }
            '\'' | '"' => {
                let quote = self.bump().unwrap_or(c);
                let mut value = String::new();
                loop {
                    match self.peek() {
                        None => {
                            return Err(JsonPathError::new("unterminated string literal", start));
                        }
                        Some(ch) if ch == quote => {
                            self.bump();
                            if self.peek() == Some(quote) {
                                self.bump();
                                value.push(quote);
                            } else {
                                break;
                            }
                        }
                        Some('\\') => {
                            self.bump();
                            match self.bump() {
                                Some('n') => value.push('\n'),
                                Some('t') => value.push('\t'),
                                Some('r') => value.push('\r'),
                                Some(other) => value.push(other),
                                None => {
                                    return Err(JsonPathError::new(
                                        "unterminated string literal",
                                        start,
                                    ));
                                }
                            }
                        }
                        Some(ch) => {
                            self.bump();
                            value.push(ch);
                        }
                    }
                }
                JsonTokenKind::String(value)
            }
            c if c.is_ascii_digit() => {
                let digits_start = self.pos;
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.bump();
                }
                let text = &self.input[digits_start..self.pos];
                let value = text.parse::<i64>().map_err(|_| {
                    JsonPathError::new("numeric literal is out of range", digits_start)
                })?;
                JsonTokenKind::Number(value)
            }
            c if c.is_alphabetic() || c == '_' => {
                let word_start = self.pos;
                while self.peek().is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    self.bump();
                }
                JsonTokenKind::Ident(self.input[word_start..self.pos].to_string())
            }
            _ => {
                return Err(JsonPathError::new(
                    format!("unexpected character {c:?}"),
                    start,
                ));
            }
        };
        Ok(self.token(kind, start))
    }
}

struct JsonPathParser {
    tokens: Vec<JsonToken>,
    index: usize,
}

impl JsonPathParser {
    fn peek(&self) -> &JsonToken {
        &self.tokens[self.index.min(self.tokens.len() - 1)]
    }

    fn advance(&mut self) -> JsonToken {
        let token = self.peek().clone();
        if self.index + 1 < self.tokens.len() {
            self.index += 1;
        }
        token
    }

    fn check(&self, kind: &JsonTokenKind) -> bool {
        &self.peek().kind == kind
    }

    fn eat(&mut self, kind: &JsonTokenKind) -> bool {
        if self.check(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, kind: &JsonTokenKind) -> Result<JsonToken, JsonPathError> {
        if self.check(kind) {
            Ok(self.advance())
        } else {
            Err(self.error())
        }
    }

    fn check_ident(&self, word: &str) -> bool {
        matches!(&self.peek().kind, JsonTokenKind::Ident(actual) if actual == word)
    }

    fn eat_ident(&mut self, word: &str) -> bool {
        if self.check_ident(word) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn error(&self) -> JsonPathError {
        JsonPathError::new("syntax error", self.peek().span.start)
    }

    fn parse_path(&mut self) -> Result<JsonPath, JsonPathError> {
        let start = self.peek().span.start;
        let mode = if self.eat_ident("strict") {
            JsonPathMode::Strict
        } else {
            let _ = self.eat_ident("lax");
            JsonPathMode::Lax
        };
        let expr = self.parse_binary(0)?;
        if !self.check(&JsonTokenKind::Eof) {
            return Err(self.error());
        }
        Ok(JsonPath {
            mode,
            expr,
            span: Span::new(start, self.peek().span.start),
        })
    }

    fn binary_op(&self) -> Option<(JsonPathBinaryOp, u8)> {
        let (op, precedence) = match &self.peek().kind {
            JsonTokenKind::OrOr => (JsonPathBinaryOp::Or, 1),
            JsonTokenKind::AndAnd => (JsonPathBinaryOp::And, 2),
            JsonTokenKind::Eq => (JsonPathBinaryOp::Eq, 3),
            JsonTokenKind::NotEq => (JsonPathBinaryOp::NotEq, 3),
            JsonTokenKind::Lt => (JsonPathBinaryOp::Lt, 3),
            JsonTokenKind::LtEq => (JsonPathBinaryOp::LtEq, 3),
            JsonTokenKind::Gt => (JsonPathBinaryOp::Gt, 3),
            JsonTokenKind::GtEq => (JsonPathBinaryOp::GtEq, 3),
            JsonTokenKind::Plus => (JsonPathBinaryOp::Add, 4),
            JsonTokenKind::Minus => (JsonPathBinaryOp::Sub, 4),
            JsonTokenKind::Star => (JsonPathBinaryOp::Mul, 5),
            JsonTokenKind::Slash => (JsonPathBinaryOp::Div, 5),
            JsonTokenKind::Percent => (JsonPathBinaryOp::Mod, 5),
            _ => return None,
        };
        Some((op, precedence))
    }

    fn parse_binary(&mut self, min_precedence: u8) -> Result<JsonPathExpr, JsonPathError> {
        let mut left = self.parse_unary()?;
        while let Some((op, precedence)) = self.binary_op() {
            if precedence < min_precedence {
                break;
            }
            self.advance();
            let right = self.parse_binary(precedence + 1)?;
            left = JsonPathExpr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<JsonPathExpr, JsonPathError> {
        if self.eat(&JsonTokenKind::Bang) {
            let expr = self.parse_unary()?;
            return Ok(JsonPathExpr::Unary {
                op: JsonPathUnaryOp::Not,
                expr: Box::new(expr),
            });
        }
        if self.eat(&JsonTokenKind::Minus) {
            let expr = self.parse_unary()?;
            return Ok(JsonPathExpr::Unary {
                op: JsonPathUnaryOp::Minus,
                expr: Box::new(expr),
            });
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Result<JsonPathExpr, JsonPathError> {
        let mut expr = self.parse_primary()?;
        loop {
            if self.eat(&JsonTokenKind::Dot) {
                if self.eat(&JsonTokenKind::Star) {
                    if self.eat(&JsonTokenKind::Star) {
                        if self.eat(&JsonTokenKind::Dot) {
                            let key = self.parse_member_key()?;
                            expr = JsonPathExpr::Member {
                                base: Box::new(expr),
                                key,
                                recursive: true,
                            };
                        } else {
                            expr = JsonPathExpr::Wildcard {
                                base: Box::new(expr),
                            };
                        }
                    } else {
                        expr = JsonPathExpr::Wildcard {
                            base: Box::new(expr),
                        };
                    }
                } else {
                    let key = self.parse_member_key()?;
                    if self.eat(&JsonTokenKind::LParen) {
                        let args = self.parse_arguments()?;
                        expr = JsonPathExpr::Function { name: key, args };
                    } else {
                        expr = JsonPathExpr::Member {
                            base: Box::new(expr),
                            key,
                            recursive: false,
                        };
                    }
                }
            } else if self.eat(&JsonTokenKind::LBracket) {
                expr = self.parse_array_step(expr)?;
            } else if self.eat(&JsonTokenKind::Question) {
                self.expect(&JsonTokenKind::LParen)?;
                let predicate = self.parse_binary(0)?;
                self.expect(&JsonTokenKind::RParen)?;
                expr = JsonPathExpr::Filter {
                    base: Box::new(expr),
                    predicate: Box::new(predicate),
                };
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_member_key(&mut self) -> Result<String, JsonPathError> {
        match self.peek().kind.clone() {
            JsonTokenKind::Ident(word) => {
                self.advance();
                Ok(word)
            }
            JsonTokenKind::String(value) => {
                self.advance();
                Ok(value)
            }
            _ => Err(self.error()),
        }
    }

    fn parse_array_step(&mut self, base: JsonPathExpr) -> Result<JsonPathExpr, JsonPathError> {
        if self.eat(&JsonTokenKind::Star) {
            self.expect(&JsonTokenKind::RBracket)?;
            return Ok(JsonPathExpr::ArrayIndex {
                base: Box::new(base),
                selector: ArraySelector::Wildcard,
            });
        }
        if self.eat(&JsonTokenKind::Question) {
            self.expect(&JsonTokenKind::LParen)?;
            let predicate = self.parse_binary(0)?;
            self.expect(&JsonTokenKind::RParen)?;
            self.expect(&JsonTokenKind::RBracket)?;
            return Ok(JsonPathExpr::Filter {
                base: Box::new(base),
                predicate: Box::new(predicate),
            });
        }
        if let JsonTokenKind::String(value) = self.peek().kind.clone() {
            self.advance();
            self.expect(&JsonTokenKind::RBracket)?;
            return Ok(JsonPathExpr::Member {
                base: Box::new(base),
                key: value,
                recursive: false,
            });
        }
        if self.eat_ident("last") {
            self.expect(&JsonTokenKind::RBracket)?;
            return Ok(JsonPathExpr::ArrayIndex {
                base: Box::new(base),
                selector: ArraySelector::Last,
            });
        }
        let JsonTokenKind::Number(start) = self.peek().kind else {
            return Err(self.error());
        };
        self.advance();
        if self.eat_ident("to") {
            let end = match self.peek().kind {
                JsonTokenKind::Number(end) => {
                    self.advance();
                    Some(end)
                }
                _ => return Err(self.error()),
            };
            self.expect(&JsonTokenKind::RBracket)?;
            return Ok(JsonPathExpr::ArrayIndex {
                base: Box::new(base),
                selector: ArraySelector::Range {
                    start: Some(start),
                    end,
                },
            });
        }
        self.expect(&JsonTokenKind::RBracket)?;
        Ok(JsonPathExpr::ArrayIndex {
            base: Box::new(base),
            selector: ArraySelector::Index(start),
        })
    }

    fn parse_arguments(&mut self) -> Result<Vec<JsonPathExpr>, JsonPathError> {
        let mut args = Vec::new();
        if self.eat(&JsonTokenKind::RParen) {
            return Ok(args);
        }
        loop {
            args.push(self.parse_binary(0)?);
            if !self.eat(&JsonTokenKind::Comma) {
                break;
            }
        }
        self.expect(&JsonTokenKind::RParen)?;
        Ok(args)
    }

    fn parse_primary(&mut self) -> Result<JsonPathExpr, JsonPathError> {
        match self.peek().kind.clone() {
            JsonTokenKind::Dollar => {
                self.advance();
                Ok(JsonPathExpr::Root)
            }
            JsonTokenKind::At => {
                self.advance();
                Ok(JsonPathExpr::Current)
            }
            JsonTokenKind::Number(value) => {
                self.advance();
                Ok(JsonPathExpr::Literal(JsonPathLiteral::Number(value)))
            }
            JsonTokenKind::String(value) => {
                self.advance();
                Ok(JsonPathExpr::Literal(JsonPathLiteral::String(value)))
            }
            JsonTokenKind::LParen => {
                self.advance();
                let expr = self.parse_binary(0)?;
                self.expect(&JsonTokenKind::RParen)?;
                Ok(expr)
            }
            JsonTokenKind::Ident(word) => {
                self.advance();
                match word.as_str() {
                    "true" => Ok(JsonPathExpr::Literal(JsonPathLiteral::True)),
                    "false" => Ok(JsonPathExpr::Literal(JsonPathLiteral::False)),
                    "null" => Ok(JsonPathExpr::Literal(JsonPathLiteral::Null)),
                    _ => {
                        if self.eat(&JsonTokenKind::LParen) {
                            let args = self.parse_arguments()?;
                            Ok(JsonPathExpr::Function { name: word, args })
                        } else {
                            Err(self.error())
                        }
                    }
                }
            }
            _ => Err(self.error()),
        }
    }
}
