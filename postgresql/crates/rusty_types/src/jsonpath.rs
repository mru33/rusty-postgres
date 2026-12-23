//! SQL/JSON path expressions.
//!
//! [`JsonPath`] parses PostgreSQL `jsonpath` text such as `$.a[0]`,
//! `$.**.b`, and `$ ? (@.price < 10)`. Evaluation returns an item sequence and
//! supports both lax and strict modes; strict mode reports structural errors
//! instead of silently skipping mismatched items.

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::json::JsonValue;
use crate::jsonb::Jsonb;
use crate::numeric::Numeric;

/// Evaluation mode for a JSON path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum JsonPathMode {
    /// Unwrap and skip mismatched items.
    #[default]
    Lax,
    /// Report structural mismatches as errors.
    Strict,
}

/// A parsed JSON path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonPath {
    mode: JsonPathMode,
    steps: Vec<JsonPathStep>,
}

impl JsonPath {
    /// Parses JSON path text.
    ///
    /// # Errors
    ///
    /// Returns [`JsonPathError::Parse`] with a byte position for malformed
    /// syntax.
    pub fn parse(input: &str) -> Result<Self, JsonPathError> {
        Parser::new(input).parse_path()
    }

    /// Builds a path from an evaluation mode and steps.
    pub fn from_steps(mode: JsonPathMode, steps: Vec<JsonPathStep>) -> Self {
        Self { mode, steps }
    }

    /// Returns the declared evaluation mode.
    pub const fn mode(&self) -> JsonPathMode {
        self.mode
    }

    /// Returns the path steps.
    pub fn steps(&self) -> &[JsonPathStep] {
        &self.steps
    }

    /// Evaluates in the path's declared mode.
    ///
    /// # Errors
    ///
    /// Returns [`JsonPathError::Structural`] for strict-mode mismatches and
    /// [`JsonPathError::Unsupported`] for unsupported methods or filters.
    pub fn evaluate(&self, value: &Jsonb) -> Result<Vec<JsonValue>, JsonPathError> {
        self.evaluate_with_mode(value, self.mode)
    }

    /// Evaluates in an explicit mode.
    ///
    /// # Errors
    ///
    /// Returns [`JsonPathError::Structural`] for strict-mode mismatches and
    /// [`JsonPathError::Unsupported`] for unsupported methods or filters.
    pub fn evaluate_with_mode(
        &self,
        value: &Jsonb,
        mode: JsonPathMode,
    ) -> Result<Vec<JsonValue>, JsonPathError> {
        let root = value.as_value().clone();
        apply_steps(vec![root.clone()], &self.steps, mode, &root)
    }
}

impl fmt::Display for JsonPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.mode == JsonPathMode::Strict {
            f.write_str("strict ")?;
        }
        f.write_str("$")?;
        write_steps(f, &self.steps)
    }
}

impl FromStr for JsonPath {
    type Err = JsonPathError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// One step of a JSON path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsonPathStep {
    /// `.name` member access.
    Member(String),
    /// `.*` member wildcard.
    MemberWildcard,
    /// `[index]` array element.
    ArrayIndex(i32),
    /// `[i,j,...]` array indexes.
    ArrayIndexes(Vec<i32>),
    /// `[*]` array wildcard.
    ArrayWildcard,
    /// `.**` recursive descent.
    Recursive,
    /// `?(...)` filter.
    Filter(JsonPathExpr),
    /// `.method()` path method.
    Method(JsonPathMethod),
}

/// A JSON path method.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JsonPathMethod {
    /// `type()`.
    Type,
    /// `size()`.
    Size,
    /// `double()`.
    Double,
    /// `keyvalue()`.
    KeyValue,
}

impl fmt::Display for JsonPathMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Type => "type",
            Self::Size => "size",
            Self::Double => "double",
            Self::KeyValue => "keyvalue",
        })
    }
}

/// A reference to the current item (`@`) or root (`$`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonPathRef {
    /// Whether the reference starts at the root.
    pub from_root: bool,
    /// Steps applied to the referenced item.
    pub steps: Vec<JsonPathStep>,
}

impl fmt::Display for JsonPathRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.from_root { "$" } else { "@" })?;
        write_steps(f, &self.steps)
    }
}

/// An operand in a filter expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsonPathOperand {
    /// A `@` or `$` path reference.
    Path(JsonPathRef),
    /// A literal JSON value.
    Literal(JsonValue),
}

impl fmt::Display for JsonPathOperand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(path) => write!(f, "{path}"),
            Self::Literal(value) => write!(f, "{value}"),
        }
    }
}

/// A comparison operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CompareOp {
    /// `==`.
    Equal,
    /// `!=`.
    NotEqual,
    /// `<`.
    Less,
    /// `<=`.
    LessEqual,
    /// `>`.
    Greater,
    /// `>=`.
    GreaterEqual,
}

impl fmt::Display for CompareOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Equal => "==",
            Self::NotEqual => "!=",
            Self::Less => "<",
            Self::LessEqual => "<=",
            Self::Greater => ">",
            Self::GreaterEqual => ">=",
        })
    }
}

/// A filter expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsonPathExpr {
    /// Operand existence test.
    Exists(JsonPathOperand),
    /// Scalar comparison.
    Comparison {
        /// Left operand.
        left: JsonPathOperand,
        /// Comparison operator.
        operator: CompareOp,
        /// Right operand.
        right: JsonPathOperand,
    },
    /// Logical AND.
    And(Box<JsonPathExpr>, Box<JsonPathExpr>),
    /// Logical OR.
    Or(Box<JsonPathExpr>, Box<JsonPathExpr>),
    /// Logical NOT.
    Not(Box<JsonPathExpr>),
    /// `starts with`.
    StartsWith {
        /// Left operand.
        left: JsonPathOperand,
        /// Right operand.
        right: JsonPathOperand,
    },
    /// `like_regex`.
    LikeRegex {
        /// Left operand.
        left: JsonPathOperand,
        /// Regular expression pattern.
        pattern: String,
        /// Flag letters.
        flags: String,
    },
    /// A bare literal, interpreted by JSON truthiness.
    Literal(JsonValue),
}

/// An error from parsing or evaluating a JSON path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsonPathError {
    /// Syntax error.
    Parse {
        /// Byte offset in the path text.
        position: usize,
        /// Description of the problem.
        message: String,
    },
    /// Strict-mode structural mismatch.
    Structural {
        /// Description of the mismatch.
        message: String,
    },
    /// Unsupported feature.
    Unsupported(String),
}

impl fmt::Display for JsonPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse { position, message } => {
                write!(f, "JSON path parse error at byte {position}: {message}")
            }
            Self::Structural { message } => write!(f, "JSON path structural error: {message}"),
            Self::Unsupported(feature) => write!(f, "unsupported JSON path feature: {feature}"),
        }
    }
}

impl Error for JsonPathError {}

impl From<crate::json::JsonError> for JsonPathError {
    fn from(error: crate::json::JsonError) -> Self {
        Self::Parse {
            position: 0,
            message: error.to_string(),
        }
    }
}

/// Applies path steps to a sequence of items.
fn apply_steps(
    items: Vec<JsonValue>,
    steps: &[JsonPathStep],
    mode: JsonPathMode,
    root: &JsonValue,
) -> Result<Vec<JsonValue>, JsonPathError> {
    let mut current = items;
    for step in steps {
        let mut next = Vec::new();
        for item in current {
            apply_step(&item, step, mode, root, &mut next)?;
        }
        current = next;
    }
    Ok(current)
}

/// Applies one step to one item.
fn apply_step(
    item: &JsonValue,
    step: &JsonPathStep,
    mode: JsonPathMode,
    root: &JsonValue,
    output: &mut Vec<JsonValue>,
) -> Result<(), JsonPathError> {
    match step {
        JsonPathStep::Member(name) => match item {
            JsonValue::Object(entries) => {
                if let Some((_, value)) = entries.iter().find(|(key, _)| key == name) {
                    output.push(value.clone());
                } else if mode == JsonPathMode::Strict {
                    return Err(structural(format!("member {name:?} not found")));
                }
            }
            JsonValue::Array(items) if mode == JsonPathMode::Lax => {
                for item in items {
                    apply_step(item, step, mode, root, output)?;
                }
            }
            _ if mode == JsonPathMode::Strict => {
                return Err(structural("member access requires an object"));
            }
            _ => {}
        },
        JsonPathStep::MemberWildcard => match item {
            JsonValue::Object(entries) => {
                output.extend(entries.iter().map(|(_, value)| value.clone()));
            }
            JsonValue::Array(items) if mode == JsonPathMode::Lax => {
                output.extend(items.iter().cloned());
            }
            _ if mode == JsonPathMode::Strict => {
                return Err(structural("member wildcard requires an object"));
            }
            _ => {}
        },
        JsonPathStep::ArrayIndex(index) => {
            apply_index(item, *index, mode, output)?;
        }
        JsonPathStep::ArrayIndexes(indexes) => {
            for index in indexes {
                apply_index(item, *index, mode, output)?;
            }
        }
        JsonPathStep::ArrayWildcard => match item {
            JsonValue::Array(items) => output.extend(items.iter().cloned()),
            _ if mode == JsonPathMode::Strict => {
                return Err(structural("array wildcard requires an array"));
            }
            _ => output.push(item.clone()),
        },
        JsonPathStep::Recursive => {
            collect_recursive(item, output);
        }
        JsonPathStep::Filter(expression) => match item {
            JsonValue::Array(items) => {
                for item in items {
                    if evaluate_expression(expression, item, root, mode)? {
                        output.push(item.clone());
                    }
                }
            }
            _ => {
                if evaluate_expression(expression, item, root, mode)? {
                    output.push(item.clone());
                }
            }
        },
        JsonPathStep::Method(method) => apply_method(item, *method, mode, output)?,
    }
    Ok(())
}

/// Applies an array index.
fn apply_index(
    item: &JsonValue,
    index: i32,
    mode: JsonPathMode,
    output: &mut Vec<JsonValue>,
) -> Result<(), JsonPathError> {
    match item {
        JsonValue::Array(items) => {
            if let Some(position) = resolve_index(i64::from(index), items.len()) {
                output.push(items[position].clone());
            } else if mode == JsonPathMode::Strict {
                return Err(structural(format!("array index {index} is out of bounds")));
            }
        }
        _ if mode == JsonPathMode::Strict => {
            return Err(structural("array index requires an array"));
        }
        _ => {
            if index == 0 {
                output.push(item.clone());
            }
        }
    }
    Ok(())
}

/// Resolves a possibly negative index.
fn resolve_index(index: i64, length: usize) -> Option<usize> {
    if index >= 0 {
        usize::try_from(index).ok().filter(|index| *index < length)
    } else {
        let from_end = usize::try_from(index.unsigned_abs()).ok()?;
        if from_end == 0 || from_end > length {
            None
        } else {
            Some(length - from_end)
        }
    }
}

/// Collects an item and all descendants in pre-order.
fn collect_recursive(item: &JsonValue, output: &mut Vec<JsonValue>) {
    output.push(item.clone());
    match item {
        JsonValue::Array(items) => {
            for item in items {
                collect_recursive(item, output);
            }
        }
        JsonValue::Object(entries) => {
            for (_, value) in entries {
                collect_recursive(value, output);
            }
        }
        _ => {}
    }
}

/// Applies a path method.
fn apply_method(
    item: &JsonValue,
    method: JsonPathMethod,
    mode: JsonPathMode,
    output: &mut Vec<JsonValue>,
) -> Result<(), JsonPathError> {
    match method {
        JsonPathMethod::Type => output.push(JsonValue::String(item.type_name().to_owned())),
        JsonPathMethod::Size => {
            let size = match item {
                JsonValue::Array(items) => items.len(),
                JsonValue::Object(entries) => entries.len(),
                JsonValue::String(text) => text.chars().count(),
                _ => 1,
            };
            output.push(JsonValue::Number(size.to_string()));
        }
        JsonPathMethod::Double => match item {
            JsonValue::Number(text) => output.push(JsonValue::Number(text.clone())),
            JsonValue::String(text) => {
                if let Ok(value) = text.parse::<f64>() {
                    output.push(JsonValue::Number(value.to_string()));
                } else if mode == JsonPathMode::Strict {
                    return Err(structural("double() requires a numeric value"));
                }
            }
            _ if mode == JsonPathMode::Strict => {
                return Err(structural("double() requires a numeric value"));
            }
            _ => {}
        },
        JsonPathMethod::KeyValue => match item {
            JsonValue::Object(entries) => {
                for (key, value) in entries {
                    output.push(JsonValue::Object(vec![
                        ("key".to_owned(), JsonValue::String(key.clone())),
                        ("value".to_owned(), value.clone()),
                    ]));
                }
            }
            _ if mode == JsonPathMode::Strict => {
                return Err(structural("keyvalue() requires an object"));
            }
            _ => {}
        },
    }
    Ok(())
}

/// Evaluates a filter expression.
fn evaluate_expression(
    expression: &JsonPathExpr,
    current: &JsonValue,
    root: &JsonValue,
    mode: JsonPathMode,
) -> Result<bool, JsonPathError> {
    match expression {
        JsonPathExpr::Exists(operand) => {
            Ok(!operand_values(operand, current, root, mode)?.is_empty())
        }
        JsonPathExpr::Comparison {
            left,
            operator,
            right,
        } => {
            let left = operand_values(left, current, root, mode)?;
            let right = operand_values(right, current, root, mode)?;
            Ok(compare_sequences(&left, &right, *operator))
        }
        JsonPathExpr::And(left, right) => Ok(evaluate_expression(left, current, root, mode)?
            && evaluate_expression(right, current, root, mode)?),
        JsonPathExpr::Or(left, right) => Ok(evaluate_expression(left, current, root, mode)?
            || evaluate_expression(right, current, root, mode)?),
        JsonPathExpr::Not(operand) => Ok(!evaluate_expression(operand, current, root, mode)?),
        JsonPathExpr::StartsWith { left, right } => {
            let left = operand_values(left, current, root, mode)?;
            let right = operand_values(right, current, root, mode)?;
            Ok(left.iter().any(|left| {
                right.iter().any(|right| match (left, right) {
                    (JsonValue::String(left), JsonValue::String(right)) => left.starts_with(right),
                    _ => false,
                })
            }))
        }
        JsonPathExpr::LikeRegex {
            left,
            pattern,
            flags,
        } => {
            let values = operand_values(left, current, root, mode)?;
            let case_insensitive = flags.contains('i');
            let dot_newline = flags.contains('s');
            for flag in flags.chars() {
                if !matches!(flag, 'i' | 's' | 'm' | 'x') {
                    return Err(JsonPathError::Unsupported(format!(
                        "like_regex flag {flag:?}"
                    )));
                }
            }
            let mut matched = false;
            for value in values {
                if let JsonValue::String(text) = value {
                    if regex_is_match(pattern, &text, case_insensitive, dot_newline)? {
                        matched = true;
                        break;
                    }
                }
            }
            Ok(matched)
        }
        JsonPathExpr::Literal(value) => Ok(match value {
            JsonValue::Bool(value) => *value,
            JsonValue::Null => false,
            _ => true,
        }),
    }
}

/// Evaluates an operand to a sequence of values.
fn operand_values(
    operand: &JsonPathOperand,
    current: &JsonValue,
    root: &JsonValue,
    mode: JsonPathMode,
) -> Result<Vec<JsonValue>, JsonPathError> {
    match operand {
        JsonPathOperand::Literal(value) => Ok(vec![value.clone()]),
        JsonPathOperand::Path(path) => {
            let start = if path.from_root {
                root.clone()
            } else {
                current.clone()
            };
            apply_steps(vec![start], &path.steps, mode, root)
        }
    }
}

/// Compares two value sequences with SQL/JSON any-pair semantics.
fn compare_sequences(left: &[JsonValue], right: &[JsonValue], operator: CompareOp) -> bool {
    match operator {
        CompareOp::Equal => left.iter().any(|left| {
            right
                .iter()
                .any(|right| compare_values(left, right) == Some(std::cmp::Ordering::Equal))
        }),
        CompareOp::NotEqual => !left.iter().any(|left| {
            right
                .iter()
                .any(|right| compare_values(left, right) == Some(std::cmp::Ordering::Equal))
        }),
        CompareOp::Less => left.iter().any(|left| {
            right
                .iter()
                .any(|right| compare_values(left, right).is_some_and(|order| order.is_lt()))
        }),
        CompareOp::LessEqual => left.iter().any(|left| {
            right
                .iter()
                .any(|right| compare_values(left, right).is_some_and(|order| order.is_le()))
        }),
        CompareOp::Greater => left.iter().any(|left| {
            right
                .iter()
                .any(|right| compare_values(left, right).is_some_and(|order| order.is_gt()))
        }),
        CompareOp::GreaterEqual => left.iter().any(|left| {
            right
                .iter()
                .any(|right| compare_values(left, right).is_some_and(|order| order.is_ge()))
        }),
    }
}

/// Compares two JSON values, returning `None` for incomparable types.
fn compare_values(left: &JsonValue, right: &JsonValue) -> Option<std::cmp::Ordering> {
    match (left, right) {
        (JsonValue::Number(left), JsonValue::Number(right)) => {
            match (Numeric::parse(left), Numeric::parse(right)) {
                (Ok(left), Ok(right)) => Some(left.cmp(&right)),
                _ => Some(left.cmp(right)),
            }
        }
        (JsonValue::String(left), JsonValue::String(right)) => Some(left.cmp(right)),
        (JsonValue::Bool(left), JsonValue::Bool(right)) => Some(left.cmp(right)),
        (JsonValue::Null, JsonValue::Null) => Some(std::cmp::Ordering::Equal),
        _ => None,
    }
}

/// Builds a structural error.
fn structural(message: impl Into<String>) -> JsonPathError {
    JsonPathError::Structural {
        message: message.into(),
    }
}

/// Writes path steps.
fn write_steps(f: &mut fmt::Formatter<'_>, steps: &[JsonPathStep]) -> fmt::Result {
    for step in steps {
        match step {
            JsonPathStep::Member(name) => {
                f.write_str(".")?;
                write_member_name(f, name)?;
            }
            JsonPathStep::MemberWildcard => f.write_str(".*")?,
            JsonPathStep::ArrayIndex(index) => write!(f, "[{index}]")?,
            JsonPathStep::ArrayIndexes(indexes) => {
                f.write_str("[")?;
                for (position, index) in indexes.iter().enumerate() {
                    if position != 0 {
                        f.write_str(",")?;
                    }
                    write!(f, "{index}")?;
                }
                f.write_str("]")?;
            }
            JsonPathStep::ArrayWildcard => f.write_str("[*]")?,
            JsonPathStep::Recursive => f.write_str(".**")?,
            JsonPathStep::Filter(expression) => write!(f, "?({expression})")?,
            JsonPathStep::Method(method) => write!(f, ".{method}()")?,
        }
    }
    Ok(())
}

/// Writes an object member name, quoting when needed.
fn write_member_name(f: &mut fmt::Formatter<'_>, name: &str) -> fmt::Result {
    let simple = !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|character| character.is_alphabetic() || character == '_')
        && name
            .chars()
            .all(|character| character.is_alphanumeric() || character == '_');
    if simple {
        f.write_str(name)
    } else {
        f.write_str("\"")?;
        for character in name.chars() {
            match character {
                '"' => f.write_str("\\\"")?,
                '\\' => f.write_str("\\\\")?,
                '\n' => f.write_str("\\n")?,
                '\r' => f.write_str("\\r")?,
                '\t' => f.write_str("\\t")?,
                character => write!(f, "{character}")?,
            }
        }
        f.write_str("\"")
    }
}

impl fmt::Display for JsonPathExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exists(operand) => write!(f, "{operand}"),
            Self::Comparison {
                left,
                operator,
                right,
            } => write!(f, "{left} {operator} {right}"),
            Self::And(left, right) => {
                write_expr_child(f, left, 2)?;
                f.write_str(" && ")?;
                write_expr_child(f, right, 2)
            }
            Self::Or(left, right) => {
                write_expr_child(f, left, 1)?;
                f.write_str(" || ")?;
                write_expr_child(f, right, 1)
            }
            Self::Not(operand) => {
                f.write_str("!")?;
                write_expr_child(f, operand, 3)
            }
            Self::StartsWith { left, right } => {
                write!(f, "{left} starts with {right}")
            }
            Self::LikeRegex {
                left,
                pattern,
                flags,
            } => {
                write!(
                    f,
                    "{left} like_regex {}",
                    JsonValue::String(pattern.clone())
                )?;
                if !flags.is_empty() {
                    write!(f, " flag {}", JsonValue::String(flags.clone()))?;
                }
                Ok(())
            }
            Self::Literal(value) => write!(f, "{value}"),
        }
    }
}

/// Returns the display precedence of an expression.
fn expression_precedence(expression: &JsonPathExpr) -> u8 {
    match expression {
        JsonPathExpr::Or(_, _) => 1,
        JsonPathExpr::And(_, _) => 2,
        JsonPathExpr::Not(_) => 3,
        _ => 4,
    }
}

/// Writes an expression child with parentheses when needed.
fn write_expr_child(
    f: &mut fmt::Formatter<'_>,
    expression: &JsonPathExpr,
    precedence: u8,
) -> fmt::Result {
    if expression_precedence(expression) < precedence {
        write!(f, "({expression})")
    } else {
        write!(f, "{expression}")
    }
}

/// Recursive-descent JSON path parser.
struct Parser<'a> {
    input: &'a str,
    position: usize,
}

impl<'a> Parser<'a> {
    /// Creates a parser.
    fn new(input: &'a str) -> Self {
        Self { input, position: 0 }
    }

    /// Returns the unconsumed input.
    fn rest(&self) -> &'a str {
        &self.input[self.position..]
    }

    /// Returns the next character.
    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    /// Consumes one character.
    fn bump(&mut self) -> Option<char> {
        let character = self.peek()?;
        self.position += character.len_utf8();
        Some(character)
    }

    /// Skips whitespace.
    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(character) if character.is_whitespace()) {
            self.bump();
        }
    }

    /// Builds a parse error at the current position.
    fn error(&self, message: impl Into<String>) -> JsonPathError {
        JsonPathError::Parse {
            position: self.position,
            message: message.into(),
        }
    }

    /// Consumes `text` when present.
    fn consume(&mut self, text: &str) -> bool {
        if self.rest().starts_with(text) {
            self.position += text.len();
            true
        } else {
            false
        }
    }

    /// Parses a complete path.
    fn parse_path(&mut self) -> Result<JsonPath, JsonPathError> {
        self.skip_whitespace();
        let mode = if self.consume_word("strict") {
            JsonPathMode::Strict
        } else {
            self.consume_word("lax");
            JsonPathMode::Lax
        };
        self.skip_whitespace();
        if !self.consume("$") {
            return Err(self.error("path must start with '$'"));
        }
        let steps = self.parse_steps()?;
        self.skip_whitespace();
        if !self.rest().is_empty() {
            return Err(self.error("trailing characters after path"));
        }
        Ok(JsonPath { mode, steps })
    }

    /// Consumes a keyword followed by a non-identifier character.
    fn consume_word(&mut self, word: &str) -> bool {
        if self.rest().starts_with(word) {
            let rest = &self.rest()[word.len()..];
            if rest
                .chars()
                .next()
                .is_none_or(|character| !character.is_alphanumeric() && character != '_')
            {
                self.position += word.len();
                return true;
            }
        }
        false
    }

    /// Parses zero or more path steps.
    fn parse_steps(&mut self) -> Result<Vec<JsonPathStep>, JsonPathError> {
        let mut steps = Vec::new();
        loop {
            self.skip_whitespace();
            match self.peek() {
                Some('.') => {
                    self.bump();
                    if self.peek() == Some('*') {
                        self.bump();
                        if self.peek() == Some('*') {
                            self.bump();
                            steps.push(JsonPathStep::Recursive);
                        } else {
                            steps.push(JsonPathStep::MemberWildcard);
                        }
                    } else if self.peek() == Some('"') {
                        let name = self.parse_quoted_string()?;
                        steps.push(JsonPathStep::Member(name));
                    } else {
                        let name = self.parse_identifier()?;
                        if name.is_empty() {
                            return Err(self.error("expected a member name"));
                        }
                        if self.consume("(") {
                            let method = match name.as_str() {
                                "type" => JsonPathMethod::Type,
                                "size" => JsonPathMethod::Size,
                                "double" => JsonPathMethod::Double,
                                "keyvalue" => JsonPathMethod::KeyValue,
                                other => {
                                    return Err(self.error(format!("unknown method {other:?}")));
                                }
                            };
                            self.skip_whitespace();
                            if !self.consume(")") {
                                return Err(self.error("expected ')' after method"));
                            }
                            steps.push(JsonPathStep::Method(method));
                        } else {
                            steps.push(JsonPathStep::Member(name));
                        }
                    }
                }
                Some('[') => {
                    self.bump();
                    self.skip_whitespace();
                    if self.peek() == Some('*') {
                        self.bump();
                        self.skip_whitespace();
                        if !self.consume("]") {
                            return Err(self.error("expected ']' after '*'"));
                        }
                        steps.push(JsonPathStep::ArrayWildcard);
                    } else {
                        let mut indexes = Vec::new();
                        loop {
                            self.skip_whitespace();
                            indexes.push(self.parse_index_number()?);
                            self.skip_whitespace();
                            if self.consume(",") {
                                continue;
                            }
                            if self.consume("]") {
                                break;
                            }
                            return Err(self.error("expected ',' or ']' in array subscript"));
                        }
                        if indexes.len() == 1 {
                            steps.push(JsonPathStep::ArrayIndex(indexes[0]));
                        } else {
                            steps.push(JsonPathStep::ArrayIndexes(indexes));
                        }
                    }
                }
                Some('?') => {
                    self.bump();
                    self.skip_whitespace();
                    if !self.consume("(") {
                        return Err(self.error("expected '(' after '?'"));
                    }
                    let expression = self.parse_expression()?;
                    self.skip_whitespace();
                    if !self.consume(")") {
                        return Err(self.error("expected ')' after filter"));
                    }
                    steps.push(JsonPathStep::Filter(expression));
                }
                _ => break,
            }
        }
        Ok(steps)
    }

    /// Parses a signed array index.
    fn parse_index_number(&mut self) -> Result<i32, JsonPathError> {
        let start = self.position;
        if self.peek() == Some('-') {
            self.bump();
        }
        while matches!(self.peek(), Some(character) if character.is_ascii_digit()) {
            self.bump();
        }
        self.input[start..self.position]
            .parse()
            .map_err(|_| self.error("invalid array index"))
    }

    /// Parses an identifier.
    fn parse_identifier(&mut self) -> Result<String, JsonPathError> {
        let mut text = String::new();
        if let Some(character) = self.peek() {
            if character.is_alphabetic() || character == '_' {
                text.push(character);
                self.bump();
            }
        }
        while let Some(character) = self.peek() {
            if character.is_alphanumeric() || character == '_' {
                text.push(character);
                self.bump();
            } else {
                break;
            }
        }
        Ok(text)
    }

    /// Parses a double-quoted string using JSON escapes.
    fn parse_quoted_string(&mut self) -> Result<String, JsonPathError> {
        let start = self.position;
        if self.bump() != Some('"') {
            return Err(self.error("expected a quoted string"));
        }
        let mut escaped = false;
        while let Some(character) = self.bump() {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                let slice = &self.input[start..self.position];
                return match JsonValue::parse(slice) {
                    Ok(JsonValue::String(text)) => Ok(text),
                    _ => Err(JsonPathError::Parse {
                        position: start,
                        message: "invalid quoted string".to_owned(),
                    }),
                };
            }
        }
        Err(JsonPathError::Parse {
            position: start,
            message: "unterminated quoted string".to_owned(),
        })
    }

    /// Parses a filter expression.
    fn parse_expression(&mut self) -> Result<JsonPathExpr, JsonPathError> {
        self.parse_or()
    }

    /// Parses `||`.
    fn parse_or(&mut self) -> Result<JsonPathExpr, JsonPathError> {
        let mut expression = self.parse_and()?;
        loop {
            self.skip_whitespace();
            if self.consume("||") {
                let right = self.parse_and()?;
                expression = JsonPathExpr::Or(Box::new(expression), Box::new(right));
            } else {
                return Ok(expression);
            }
        }
    }

    /// Parses `&&`.
    fn parse_and(&mut self) -> Result<JsonPathExpr, JsonPathError> {
        let mut expression = self.parse_not()?;
        loop {
            self.skip_whitespace();
            if self.consume("&&") {
                let right = self.parse_not()?;
                expression = JsonPathExpr::And(Box::new(expression), Box::new(right));
            } else {
                return Ok(expression);
            }
        }
    }

    /// Parses `!`.
    fn parse_not(&mut self) -> Result<JsonPathExpr, JsonPathError> {
        self.skip_whitespace();
        if self.consume("!") {
            let operand = self.parse_not()?;
            Ok(JsonPathExpr::Not(Box::new(operand)))
        } else {
            self.parse_predicate()
        }
    }

    /// Parses a comparison, existence test, or parenthesized expression.
    fn parse_predicate(&mut self) -> Result<JsonPathExpr, JsonPathError> {
        self.skip_whitespace();
        if self.consume("(") {
            let expression = self.parse_expression()?;
            self.skip_whitespace();
            if !self.consume(")") {
                return Err(self.error("expected ')' in expression"));
            }
            return Ok(expression);
        }
        let left = self.parse_operand()?;
        self.skip_whitespace();
        if let Some(operator) = self.parse_comparison_operator() {
            let right = self.parse_operand()?;
            return Ok(JsonPathExpr::Comparison {
                left,
                operator,
                right,
            });
        }
        if self.consume_word("starts") {
            self.skip_whitespace();
            if !self.consume_word("with") {
                return Err(self.error("expected 'with' after 'starts'"));
            }
            let right = self.parse_operand()?;
            return Ok(JsonPathExpr::StartsWith { left, right });
        }
        if self.consume_word("like_regex") {
            self.skip_whitespace();
            let pattern = self.parse_string_operand()?;
            self.skip_whitespace();
            let flags = if self.consume_word("flag") {
                self.skip_whitespace();
                self.parse_string_operand()?
            } else {
                String::new()
            };
            return Ok(JsonPathExpr::LikeRegex {
                left,
                pattern,
                flags,
            });
        }
        match left {
            JsonPathOperand::Path(_) => Ok(JsonPathExpr::Exists(left)),
            JsonPathOperand::Literal(value) => Ok(JsonPathExpr::Literal(value)),
        }
    }

    /// Parses a comparison operator.
    fn parse_comparison_operator(&mut self) -> Option<CompareOp> {
        for (text, operator) in [
            ("==", CompareOp::Equal),
            ("!=", CompareOp::NotEqual),
            ("<=", CompareOp::LessEqual),
            (">=", CompareOp::GreaterEqual),
            ("<", CompareOp::Less),
            (">", CompareOp::Greater),
        ] {
            if self.consume(text) {
                return Some(operator);
            }
        }
        None
    }

    /// Parses an operand.
    fn parse_operand(&mut self) -> Result<JsonPathOperand, JsonPathError> {
        self.skip_whitespace();
        match self.peek() {
            Some('@') | Some('$') => {
                let from_root = self.peek() == Some('$');
                self.bump();
                let steps = self.parse_steps()?;
                Ok(JsonPathOperand::Path(JsonPathRef { from_root, steps }))
            }
            Some('"') => {
                let text = self.parse_quoted_string()?;
                Ok(JsonPathOperand::Literal(JsonValue::String(text)))
            }
            Some(character) if character.is_ascii_digit() || character == '-' => {
                let start = self.position;
                while let Some(character) = self.peek() {
                    if character.is_ascii_digit()
                        || matches!(character, '-' | '+' | '.' | 'e' | 'E')
                    {
                        self.bump();
                    } else {
                        break;
                    }
                }
                let text = &self.input[start..self.position];
                match JsonValue::parse(text) {
                    Ok(JsonValue::Number(number)) => {
                        Ok(JsonPathOperand::Literal(JsonValue::Number(number)))
                    }
                    _ => Err(JsonPathError::Parse {
                        position: start,
                        message: "invalid number literal".to_owned(),
                    }),
                }
            }
            _ => {
                if self.consume_word("true") {
                    Ok(JsonPathOperand::Literal(JsonValue::Bool(true)))
                } else if self.consume_word("false") {
                    Ok(JsonPathOperand::Literal(JsonValue::Bool(false)))
                } else if self.consume_word("null") {
                    Ok(JsonPathOperand::Literal(JsonValue::Null))
                } else if self.peek().is_some() {
                    Err(self.error("expected an operand"))
                } else {
                    Err(self.error("unexpected end of expression"))
                }
            }
        }
    }

    /// Parses a string literal operand.
    fn parse_string_operand(&mut self) -> Result<String, JsonPathError> {
        self.skip_whitespace();
        match self.parse_operand()? {
            JsonPathOperand::Literal(JsonValue::String(text)) => Ok(text),
            _ => Err(self.error("expected a string literal")),
        }
    }
}

/// A minimal regular-expression matcher for `like_regex`.
///
/// Supports literals, `.`, `^`, `$`, character classes, escapes, and the
/// `*`, `+`, and `?` quantifiers.
fn regex_is_match(
    pattern: &str,
    text: &str,
    case_insensitive: bool,
    dot_newline: bool,
) -> Result<bool, JsonPathError> {
    if pattern.contains('(') || pattern.contains(')') || pattern.contains('|') {
        return Err(JsonPathError::Unsupported(
            "regex groups and alternation".to_owned(),
        ));
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let anchor_start = pattern.first() == Some(&'^');
    let pattern = if anchor_start {
        &pattern[1..]
    } else {
        &pattern[..]
    };
    if anchor_start {
        Ok(match_from(pattern, &text, 0, case_insensitive, dot_newline))
    } else {
        for start in 0..=text.len() {
            if match_from(pattern, &text, start, case_insensitive, dot_newline) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Matches `pattern` against `text` beginning at `position`.
fn match_from(
    pattern: &[char],
    text: &[char],
    position: usize,
    case_insensitive: bool,
    dot_newline: bool,
) -> bool {
    let Some(&first) = pattern.first() else {
        return true;
    };
    if first == '$' && pattern.len() == 1 {
        return position == text.len();
    }
    let (atom, rest) = match parse_atom(pattern) {
        Some(parsed) => parsed,
        None => return false,
    };
    let (minimum, maximum, tail) = match rest.first() {
        Some('*') => (0, usize::MAX, &rest[1..]),
        Some('+') => (1, usize::MAX, &rest[1..]),
        Some('?') => (0, 1, &rest[1..]),
        _ => (1, 1, rest),
    };
    let available = text.len() - position;
    let mut count = 0;
    while count < maximum && count < available {
        if atom_matches(&atom, text[position + count], case_insensitive, dot_newline) {
            count += 1;
        } else {
            break;
        }
    }
    while count >= minimum {
        if match_from(tail, text, position + count, case_insensitive, dot_newline) {
            return true;
        }
        if count == 0 {
            break;
        }
        count -= 1;
    }
    false
}

/// A regex atom.
enum Atom {
    Literal(char),
    Any,
    Class {
        ranges: Vec<(char, char)>,
        negated: bool,
    },
    Digit,
    Word,
    Space,
}

/// Parses one atom, returning it and the remaining pattern.
fn parse_atom(pattern: &[char]) -> Option<(Atom, &[char])> {
    let (&first, rest) = pattern.split_first()?;
    match first {
        '.' => Some((Atom::Any, rest)),
        '\\' => {
            let (&escaped, rest) = rest.split_first()?;
            Some((
                match escaped {
                    'd' => Atom::Digit,
                    'w' => Atom::Word,
                    's' => Atom::Space,
                    other => Atom::Literal(other),
                },
                rest,
            ))
        }
        '[' => {
            let mut index = 0;
            let negated = rest.first() == Some(&'^');
            if negated {
                index += 1;
            }
            let mut ranges: Vec<(char, char)> = Vec::new();
            while index < rest.len() {
                if rest[index] == ']' {
                    return Some((Atom::Class { ranges, negated }, &rest[index + 1..]));
                }
                let start = rest[index];
                if index + 2 < rest.len() && rest[index + 1] == '-' && rest[index + 2] != ']' {
                    ranges.push((start, rest[index + 2]));
                    index += 3;
                } else {
                    ranges.push((start, start));
                    index += 1;
                }
            }
            None
        }
        other => Some((Atom::Literal(other), rest)),
    }
}

/// Tests an atom against one character.
fn atom_matches(atom: &Atom, character: char, case_insensitive: bool, dot_newline: bool) -> bool {
    match atom {
        Atom::Literal(expected) => {
            if case_insensitive {
                expected.eq_ignore_ascii_case(&character)
            } else {
                *expected == character
            }
        }
        Atom::Any => dot_newline || character != '\n',
        Atom::Class { ranges, negated } => {
            let character = if case_insensitive {
                character.to_ascii_lowercase()
            } else {
                character
            };
            let found = ranges.iter().any(|(start, end)| {
                let (start, end) = if case_insensitive {
                    (start.to_ascii_lowercase(), end.to_ascii_lowercase())
                } else {
                    (*start, *end)
                };
                start <= character && character <= end
            });
            found != *negated
        }
        Atom::Digit => character.is_ascii_digit(),
        Atom::Word => character.is_alphanumeric() || character == '_',
        Atom::Space => character.is_whitespace(),
    }
}
