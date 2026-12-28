//! Text JSON parsing, tree representation, and rendering.
//!
//! [`JsonValue`] preserves object key order and duplicate keys, matching the
//! `json` type's role as a validated copy of the input text. Parsing reports
//! byte offsets on error, and nesting is capped at [`MAX_DEPTH`] to protect the
//! recursive descent parser's stack.
//!
//! Canonical, deduplicated values live in [`crate::jsonb`].

use std::error::Error;
use std::fmt;
use std::str::FromStr;

/// Maximum nesting depth accepted by the parser.
pub const MAX_DEPTH: usize = 256;

/// The top-level JSON type tested by an `IS JSON` predicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonItemType {
    /// Any JSON value (`IS JSON` or `IS JSON VALUE`).
    Value,
    /// A JSON array (`IS JSON ARRAY`).
    Array,
    /// A JSON object (`IS JSON OBJECT`).
    Object,
    /// A JSON scalar (`IS JSON SCALAR`).
    Scalar,
}

/// Tests whether `input` is valid JSON of `item_type` and, when `unique_keys`
/// is `true`, whether every object at every nesting level has unique keys.
#[must_use]
pub fn is_valid_json(input: &str, item_type: JsonItemType, unique_keys: bool) -> bool {
    let Ok(value) = JsonValue::parse(input) else {
        return false;
    };
    value.matches_item_type(item_type) && (!unique_keys || value.has_unique_keys())
}

/// An error produced by JSON parsing or JSON operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonError {
    /// The input was not valid JSON.
    Parse {
        /// Byte offset in the input where the error was detected.
        position: usize,
        /// Human-readable description of the problem.
        message: String,
    },
    /// The document nests deeper than [`MAX_DEPTH`].
    DepthExceeded,
    /// The operation is not supported for this value.
    Unsupported,
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse { position, message } => {
                write!(f, "JSON parse error at byte {position}: {message}")
            }
            Self::DepthExceeded => write!(f, "JSON nesting depth exceeds {MAX_DEPTH}"),
            Self::Unsupported => f.write_str("unsupported JSON operation"),
        }
    }
}

impl Error for JsonError {}

/// A parsed JSON value.
///
/// Objects keep their entries in input order, including duplicate keys.
/// Numbers keep their original text rather than being converted to a binary
/// float, so no precision is lost.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsonValue {
    /// JSON `null`.
    Null,
    /// JSON `true` or `false`.
    Bool(bool),
    /// A JSON number, stored as its validated source text.
    Number(String),
    /// A JSON string, with escapes decoded.
    String(String),
    /// A JSON array.
    Array(Vec<JsonValue>),
    /// A JSON object, preserving order and duplicate keys.
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    /// Parses a complete JSON document.
    ///
    /// # Errors
    ///
    /// Returns [`JsonError::Parse`] with a byte offset for malformed input,
    /// or [`JsonError::DepthExceeded`] when nesting exceeds [`MAX_DEPTH`].
    pub fn parse(input: &str) -> Result<Self, JsonError> {
        let mut parser = Parser::new(input);
        parser.skip_whitespace();
        let value = parser.parse_value(0)?;
        parser.skip_whitespace();
        if parser.position != input.len() {
            return Err(parser.error("trailing characters after JSON value"));
        }
        Ok(value)
    }

    /// Returns the PostgreSQL JSON type name of this value.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool(_) => "boolean",
            Self::Number(_) => "number",
            Self::String(_) => "string",
            Self::Array(_) => "array",
            Self::Object(_) => "object",
        }
    }

    /// Returns `true` for [`JsonValue::Null`].
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Returns the array elements, or `None` when this is not an array.
    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    /// Returns the object entries, or `None` when this is not an object.
    pub fn as_object(&self) -> Option<&[(String, JsonValue)]> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    /// Returns the string contents, or `None` when this is not a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    /// Returns `true` when this value matches the requested top-level JSON
    /// type.
    #[must_use]
    pub fn matches_item_type(&self, item_type: JsonItemType) -> bool {
        match item_type {
            JsonItemType::Value => true,
            JsonItemType::Array => matches!(self, Self::Array(_)),
            JsonItemType::Object => matches!(self, Self::Object(_)),
            JsonItemType::Scalar => matches!(
                self,
                Self::Null | Self::Bool(_) | Self::Number(_) | Self::String(_)
            ),
        }
    }

    /// Returns `true` when every object in this value, including its nested
    /// values and array elements, has unique keys.
    #[must_use]
    pub fn has_unique_keys(&self) -> bool {
        match self {
            Self::Object(entries) => {
                let mut seen = std::collections::HashSet::with_capacity(entries.len());
                entries
                    .iter()
                    .all(|(key, value)| seen.insert(key.as_str()) && value.has_unique_keys())
            }
            Self::Array(items) => items.iter().all(Self::has_unique_keys),
            _ => true,
        }
    }
}

impl fmt::Display for JsonValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        render(self, f)
    }
}

impl FromStr for JsonValue {
    type Err = JsonError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Recursive-descent JSON parser with byte offset tracking.
struct Parser<'a> {
    input: &'a str,
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Parser<'a> {
    /// Creates a parser over `input`.
    fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            position: 0,
        }
    }

    /// Builds a parse error at the current position.
    fn error(&self, message: impl Into<String>) -> JsonError {
        JsonError::Parse {
            position: self.position,
            message: message.into(),
        }
    }

    /// Returns the next byte without consuming it.
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.position).copied()
    }

    /// Consumes and returns the next byte.
    fn bump(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.position += 1;
        Some(byte)
    }

    /// Skips JSON whitespace.
    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.position += 1;
        }
    }

    /// Consumes `byte` or reports an error.
    fn expect(&mut self, byte: u8) -> Result<(), JsonError> {
        if self.peek() == Some(byte) {
            self.position += 1;
            Ok(())
        } else {
            Err(self.error(format!("expected '{}'", byte as char)))
        }
    }

    /// Parses a value at nesting depth `depth`.
    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, JsonError> {
        match self.peek() {
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b't') => {
                self.parse_literal("true")?;
                Ok(JsonValue::Bool(true))
            }
            Some(b'f') => {
                self.parse_literal("false")?;
                Ok(JsonValue::Bool(false))
            }
            Some(b'n') => {
                self.parse_literal("null")?;
                Ok(JsonValue::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(_) => Err(self.error("expected a JSON value")),
            None => Err(self.error("unexpected end of input")),
        }
    }

    /// Parses an array, checking the nesting depth.
    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, JsonError> {
        if depth > MAX_DEPTH {
            return Err(JsonError::DepthExceeded);
        }
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.position += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            self.skip_whitespace();
            items.push(self.parse_value(depth)?);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.position += 1,
                Some(b']') => {
                    self.position += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(self.error("expected ',' or ']' in array")),
            }
        }
    }

    /// Parses an object, checking the nesting depth.
    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, JsonError> {
        if depth > MAX_DEPTH {
            return Err(JsonError::DepthExceeded);
        }
        self.expect(b'{')?;
        let mut entries = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.position += 1;
            return Ok(JsonValue::Object(entries));
        }
        loop {
            self.skip_whitespace();
            if self.peek() != Some(b'"') {
                return Err(self.error("expected a string object key"));
            }
            let key = self.parse_string()?;
            self.skip_whitespace();
            self.expect(b':')?;
            self.skip_whitespace();
            let value = self.parse_value(depth)?;
            entries.push((key, value));
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.position += 1,
                Some(b'}') => {
                    self.position += 1;
                    return Ok(JsonValue::Object(entries));
                }
                _ => return Err(self.error("expected ',' or '}' in object")),
            }
        }
    }

    /// Parses a quoted string, decoding escapes.
    fn parse_string(&mut self) -> Result<String, JsonError> {
        self.expect(b'"')?;
        let mut output = String::new();
        loop {
            let Some(byte) = self.peek() else {
                return Err(self.error("unterminated string"));
            };
            match byte {
                b'"' => {
                    self.position += 1;
                    return Ok(output);
                }
                b'\\' => {
                    self.position += 1;
                    self.parse_escape(&mut output)?;
                }
                0x00..=0x1f => {
                    return Err(self.error("unescaped control character in string"));
                }
                byte if byte < 0x80 => {
                    output.push(char::from(byte));
                    self.position += 1;
                }
                _ => {
                    let Some(character) = self.input[self.position..].chars().next() else {
                        return Err(self.error("invalid UTF-8 in string"));
                    };
                    output.push(character);
                    self.position += character.len_utf8();
                }
            }
        }
    }

    /// Parses one escape sequence after the backslash.
    fn parse_escape(&mut self, output: &mut String) -> Result<(), JsonError> {
        let position = self.position;
        let Some(byte) = self.bump() else {
            return Err(self.error("unterminated escape sequence"));
        };
        match byte {
            b'"' => output.push('"'),
            b'\\' => output.push('\\'),
            b'/' => output.push('/'),
            b'b' => output.push('\u{8}'),
            b'f' => output.push('\u{c}'),
            b'n' => output.push('\n'),
            b'r' => output.push('\r'),
            b't' => output.push('\t'),
            b'u' => {
                let first = self.parse_hex4()?;
                if (0xD800..=0xDBFF).contains(&first) {
                    if self.peek() != Some(b'\\') {
                        return Err(self.error("lone high surrogate"));
                    }
                    self.position += 1;
                    if self.peek() != Some(b'u') {
                        return Err(self.error("expected low surrogate after high surrogate"));
                    }
                    self.position += 1;
                    let second = self.parse_hex4()?;
                    if !(0xDC00..=0xDFFF).contains(&second) {
                        return Err(self.error("invalid low surrogate"));
                    }
                    let code = 0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00);
                    let Some(character) = char::from_u32(code) else {
                        return Err(self.error("invalid Unicode code point"));
                    };
                    output.push(character);
                } else if (0xDC00..=0xDFFF).contains(&first) {
                    return Err(self.error("lone low surrogate"));
                } else {
                    let Some(character) = char::from_u32(first) else {
                        return Err(self.error("invalid Unicode code point"));
                    };
                    output.push(character);
                }
            }
            _ => {
                return Err(JsonError::Parse {
                    position,
                    message: "invalid escape character".to_owned(),
                });
            }
        }
        Ok(())
    }

    /// Parses exactly four hexadecimal digits.
    fn parse_hex4(&mut self) -> Result<u32, JsonError> {
        let mut value = 0u32;
        for _ in 0..4 {
            let position = self.position;
            let Some(byte) = self.bump() else {
                return Err(self.error("incomplete \\u escape"));
            };
            let digit = match byte {
                b'0'..=b'9' => u32::from(byte - b'0'),
                b'a'..=b'f' => u32::from(byte - b'a') + 10,
                b'A'..=b'F' => u32::from(byte - b'A') + 10,
                _ => {
                    return Err(JsonError::Parse {
                        position,
                        message: "invalid hexadecimal digit in \\u escape".to_owned(),
                    });
                }
            };
            value = value * 16 + digit;
        }
        Ok(value)
    }

    /// Parses a JSON number, validating its grammar.
    fn parse_number(&mut self) -> Result<JsonValue, JsonError> {
        let start = self.position;
        if self.peek() == Some(b'-') {
            self.position += 1;
        }
        match self.peek() {
            Some(b'0') => self.position += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.position += 1;
                }
            }
            _ => return Err(self.error("invalid number")),
        }
        if self.peek() == Some(b'.') {
            self.position += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.error("expected a digit after the decimal point"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.position += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.position += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.position += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.error("expected a digit in the exponent"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.position += 1;
            }
        }
        Ok(JsonValue::Number(
            self.input[start..self.position].to_owned(),
        ))
    }

    /// Parses an exact keyword such as `true`.
    fn parse_literal(&mut self, literal: &str) -> Result<(), JsonError> {
        if self.bytes[self.position..].starts_with(literal.as_bytes()) {
            self.position += literal.len();
            Ok(())
        } else {
            Err(self.error(format!("expected '{literal}'")))
        }
    }
}

/// Writes a JSON value in compact text form.
fn render(value: &JsonValue, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match value {
        JsonValue::Null => f.write_str("null"),
        JsonValue::Bool(true) => f.write_str("true"),
        JsonValue::Bool(false) => f.write_str("false"),
        JsonValue::Number(text) => f.write_str(text),
        JsonValue::String(text) => render_string(text, f),
        JsonValue::Array(items) => {
            f.write_str("[")?;
            for (index, item) in items.iter().enumerate() {
                if index != 0 {
                    f.write_str(",")?;
                }
                render(item, f)?;
            }
            f.write_str("]")
        }
        JsonValue::Object(entries) => {
            f.write_str("{")?;
            for (index, (key, item)) in entries.iter().enumerate() {
                if index != 0 {
                    f.write_str(",")?;
                }
                render_string(key, f)?;
                f.write_str(":")?;
                render(item, f)?;
            }
            f.write_str("}")
        }
    }
}

/// Writes a JSON string literal with escapes.
fn render_string(text: &str, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("\"")?;
    for character in text.chars() {
        match character {
            '"' => f.write_str("\\\"")?,
            '\\' => f.write_str("\\\\")?,
            '\u{8}' => f.write_str("\\b")?,
            '\u{c}' => f.write_str("\\f")?,
            '\n' => f.write_str("\\n")?,
            '\r' => f.write_str("\\r")?,
            '\t' => f.write_str("\\t")?,
            character if (character as u32) < 0x20 => {
                write!(f, "\\u{:04x}", character as u32)?;
            }
            character => write!(f, "{character}")?,
        }
    }
    f.write_str("\"")
}
