//! PostgreSQL array text format.
//!
//! The text format is `{element,...}` with nested braces for additional
//! dimensions and an optional dimension prefix such as
//! `[1:2][1:2]={{1,2},{3,4}}`. Elements are separated by commas; elements
//! containing braces, commas, quotes, backslashes, or whitespace must be
//! double-quoted, with `\"` and `\\` escapes. An unquoted `NULL` is the SQL
//! null element.
//!
//! [`Datum::Array`] stores nested arrays without dimension metadata, so its
//! `Display` output omits dimension prefixes. [`ParsedArray`] retains the
//! parsed dimensions and can render them back.

use std::fmt;

use crate::datum::Datum;
use crate::error::TypeError;

/// Maximum nesting depth accepted by the array parser.
pub const MAX_DEPTH: usize = 256;

/// One dimension of an array, with inclusive PostgreSQL bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ArrayDimension {
    /// Lower bound (normally 1).
    pub lower: i32,
    /// Upper bound (inclusive).
    pub upper: i32,
}

impl ArrayDimension {
    /// Creates a dimension.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] when `upper < lower - 1`.
    pub fn new(lower: i32, upper: i32) -> Result<Self, TypeError> {
        if i64::from(upper) < i64::from(lower) - 1 {
            return Err(TypeError::OutOfRange(format!(
                "array dimension [{lower}:{upper}]"
            )));
        }
        Ok(Self { lower, upper })
    }

    /// Returns the number of elements in this dimension.
    pub fn length(&self) -> usize {
        if self.upper < self.lower {
            0
        } else {
            (i64::from(self.upper) - i64::from(self.lower) + 1) as usize
        }
    }

    /// Returns `true` when the dimension uses the default lower bound 1.
    pub const fn is_default(&self) -> bool {
        self.lower == 1
    }
}

/// A parsed array together with its dimensions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedArray {
    dimensions: Vec<ArrayDimension>,
    elements: Vec<Option<String>>,
}

impl ParsedArray {
    /// Returns the dimensions in row-major order.
    pub fn dimensions(&self) -> &[ArrayDimension] {
        &self.dimensions
    }

    /// Returns the flattened elements in row-major order.
    ///
    /// `None` represents an unquoted `NULL`; `Some` holds the element text.
    pub fn elements(&self) -> &[Option<String>] {
        &self.elements
    }

    /// Converts to nested [`Datum::Array`] values, using `parse_element` for
    /// non-null elements.
    ///
    /// # Errors
    ///
    /// Propagates errors from `parse_element`. Structural errors are converted
    /// into the caller's error type through `From<TypeError>`.
    pub fn to_datum_with<E, F>(&self, parse_element: F) -> Result<Datum, E>
    where
        F: Fn(&str) -> Result<Datum, E>,
        E: From<TypeError>,
    {
        let mut elements = self.elements.iter();
        build_datum(&mut elements, &self.dimensions, &parse_element)
    }

    /// Converts to nested text arrays, mapping elements to [`Datum::Text`].
    ///
    /// # Errors
    ///
    /// This conversion does not fail.
    pub fn to_text_datum(&self) -> Result<Datum, TypeError> {
        self.to_datum_with(|text| Ok(Datum::Text(text.to_owned())))
    }
}

impl fmt::Display for ParsedArray {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let needs_prefix = !self.dimensions.is_empty()
            && self
                .dimensions
                .iter()
                .any(|dimension| !dimension.is_default() || dimension.upper < dimension.lower);
        if needs_prefix {
            for dimension in &self.dimensions {
                write!(f, "[{}:{}]", dimension.lower, dimension.upper)?;
            }
            f.write_str("=")?;
        }
        let mut elements = self.elements.iter();
        write_literal(f, &self.dimensions, &mut elements)
    }
}

/// Parses PostgreSQL array text.
///
/// Dimension prefixes are parsed and retained. An element type is not known,
/// so use [`ParsedArray::to_datum_with`] to build typed values.
///
/// # Errors
///
/// Returns [`TypeError::InvalidInput`] for malformed literals, ragged nesting,
/// mismatched dimensions, or unterminated quotes, and
/// [`TypeError::OutOfRange`] for invalid dimensions.
pub fn parse(input: &str) -> Result<ParsedArray, TypeError> {
    let text = input.trim();
    let mut rest = text;
    let mut dimensions = Vec::new();
    while let Some(after_open) = rest.strip_prefix('[') {
        let end = after_open.find(']').ok_or_else(|| invalid_array(input))?;
        let inner = &after_open[..end];
        let (lower, upper) = inner.split_once(':').ok_or_else(|| invalid_array(input))?;
        let lower: i32 = lower.parse().map_err(|_| invalid_array(input))?;
        let upper: i32 = upper.parse().map_err(|_| invalid_array(input))?;
        dimensions.push(ArrayDimension::new(lower, upper)?);
        rest = after_open[end + 1..].trim_start();
    }
    if !dimensions.is_empty() {
        rest = rest.strip_prefix('=').ok_or_else(|| invalid_array(input))?;
    }

    let mut parser = ArrayParser {
        characters: rest.chars().peekable(),
    };
    let node = parser.parse_node(0)?;
    parser.skip_whitespace();
    if parser.characters.next().is_some() {
        return Err(invalid_array(input));
    }
    let ArrayNode::Array(_) = &node else {
        return Err(invalid_array(input));
    };

    let mut elements = Vec::new();
    flatten(&node, &mut elements);
    let dimensions = if dimensions.is_empty() {
        dimensions_from_shape(&node)?
    } else {
        dimensions
    };
    if !element_count_matches(&dimensions, elements.len()) {
        return Err(TypeError::InvalidInput(format!(
            "array dimensions do not match {} elements",
            elements.len()
        )));
    }
    Ok(ParsedArray {
        dimensions,
        elements,
    })
}

/// Parses array text into nested [`Datum::Array`] values of text elements.
///
/// # Errors
///
/// Returns the same errors as [`parse`].
pub fn parse_datum(input: &str) -> Result<Datum, TypeError> {
    parse(input)?.to_text_datum()
}

/// Parses array text into nested [`Datum::Array`] values, using
/// `parse_element` for non-null elements.
///
/// # Errors
///
/// Returns the same errors as [`parse`], plus errors from `parse_element`.
pub fn parse_datum_with<F>(input: &str, parse_element: F) -> Result<Datum, TypeError>
where
    F: Fn(&str) -> Result<Datum, TypeError>,
{
    parse(input)?.to_datum_with(parse_element)
}

/// Formats nested [`Datum`] values as a PostgreSQL array literal.
pub fn format(values: &[Datum]) -> String {
    let mut output = String::new();
    // Writing to String via fmt::Write is infallible.
    let _ = write_datum_array(&mut output, values);
    output
}

/// Writes nested [`Datum`] values as a PostgreSQL array literal into `f`.
pub fn fmt_into(f: &mut fmt::Formatter<'_>, values: &[Datum]) -> fmt::Result {
    write_datum_array(f, values)
}

/// A parsed array element or nested array.
enum ArrayNode {
    Element(Option<String>),
    Array(Vec<ArrayNode>),
}

/// Character-level array literal parser.
struct ArrayParser<'a> {
    characters: std::iter::Peekable<std::str::Chars<'a>>,
}

impl ArrayParser<'_> {
    /// Skips whitespace.
    fn skip_whitespace(&mut self) {
        while matches!(self.characters.peek(), Some(character) if character.is_whitespace()) {
            self.characters.next();
        }
    }

    /// Parses a braced array at `depth`.
    fn parse_node(&mut self, depth: usize) -> Result<ArrayNode, TypeError> {
        if depth > MAX_DEPTH {
            return Err(TypeError::OutOfRange(format!(
                "array nesting depth exceeds {MAX_DEPTH}"
            )));
        }
        self.skip_whitespace();
        if self.characters.peek() != Some(&'{') {
            return Err(TypeError::InvalidInput(
                "expected '{' to start an array".to_owned(),
            ));
        }
        self.characters.next();
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.characters.peek() == Some(&'}') {
            self.characters.next();
            return Ok(ArrayNode::Array(items));
        }
        loop {
            self.skip_whitespace();
            let item = if self.characters.peek() == Some(&'{') {
                self.parse_node(depth + 1)?
            } else {
                ArrayNode::Element(self.parse_element()?)
            };
            items.push(item);
            self.skip_whitespace();
            match self.characters.next() {
                Some(',') => {}
                Some('}') => break,
                _ => {
                    return Err(TypeError::InvalidInput(
                        "expected ',' or '}' in array".to_owned(),
                    ));
                }
            }
        }
        Ok(ArrayNode::Array(items))
    }

    /// Parses one element, quoted or unquoted.
    fn parse_element(&mut self) -> Result<Option<String>, TypeError> {
        self.skip_whitespace();
        if self.characters.peek() == Some(&'"') {
            self.characters.next();
            let mut text = String::new();
            loop {
                match self.characters.next() {
                    Some('"') => break,
                    Some('\\') => match self.characters.next() {
                        Some(escaped) => text.push(escaped),
                        None => return Err(unterminated_element()),
                    },
                    Some(character) => text.push(character),
                    None => return Err(unterminated_element()),
                }
            }
            return Ok(Some(text));
        }
        let mut text = String::new();
        while let Some(&character) = self.characters.peek() {
            if character == ',' || character == '}' {
                break;
            }
            self.characters.next();
            if character == '\\' {
                match self.characters.next() {
                    Some(escaped) => text.push(escaped),
                    None => return Err(unterminated_element()),
                }
            } else {
                text.push(character);
            }
        }
        let text = text.trim();
        if text.is_empty() {
            return Err(TypeError::InvalidInput(
                "empty unquoted array element".to_owned(),
            ));
        }
        if text.eq_ignore_ascii_case("NULL") {
            Ok(None)
        } else {
            Ok(Some(text.to_owned()))
        }
    }
}

/// Flattens a parsed node into elements.
fn flatten(node: &ArrayNode, elements: &mut Vec<Option<String>>) {
    match node {
        ArrayNode::Element(element) => elements.push(element.clone()),
        ArrayNode::Array(items) => {
            for item in items {
                flatten(item, elements);
            }
        }
    }
}

/// Derives dimensions from the nested literal shape.
fn dimensions_from_shape(node: &ArrayNode) -> Result<Vec<ArrayDimension>, TypeError> {
    let shape = shape_of(node)?;
    shape
        .into_iter()
        .map(|length| {
            let upper = i32::try_from(length)
                .map_err(|_| TypeError::OutOfRange("array dimension too large".to_owned()))?;
            ArrayDimension::new(1, upper)
        })
        .collect()
}

/// Returns the rectangular shape of a node.
fn shape_of(node: &ArrayNode) -> Result<Vec<usize>, TypeError> {
    match node {
        ArrayNode::Element(_) => Ok(Vec::new()),
        ArrayNode::Array(items) if items.is_empty() => Ok(Vec::new()),
        ArrayNode::Array(items) => {
            let mut child_shape: Option<Vec<usize>> = None;
            for item in items {
                let item_shape = shape_of(item)?;
                match &child_shape {
                    Some(shape) if *shape != item_shape => {
                        return Err(TypeError::InvalidInput(
                            "multidimensional arrays must have matching dimensions".to_owned(),
                        ));
                    }
                    Some(_) => {}
                    None => child_shape = Some(item_shape),
                }
            }
            let mut shape = vec![items.len()];
            shape.extend(child_shape.unwrap_or_default());
            Ok(shape)
        }
    }
}

/// Returns whether the dimensions' element count matches `elements`.
fn element_count_matches(dimensions: &[ArrayDimension], elements: usize) -> bool {
    if dimensions.is_empty() {
        return elements == 0;
    }
    let mut product: usize = 1;
    for dimension in dimensions {
        match product.checked_mul(dimension.length()) {
            Some(value) => product = value,
            None => return false,
        }
    }
    product == elements
}

/// Builds nested datums from flat elements and dimensions.
fn build_datum<E, F>(
    elements: &mut std::slice::Iter<'_, Option<String>>,
    dimensions: &[ArrayDimension],
    parse_element: &F,
) -> Result<Datum, E>
where
    F: Fn(&str) -> Result<Datum, E>,
    E: From<TypeError>,
{
    let Some(dimension) = dimensions.first() else {
        return Ok(Datum::Array(Vec::new()));
    };
    let length = dimension.length();
    let mut items = Vec::with_capacity(length);
    if dimensions.len() == 1 {
        for _ in 0..length {
            let element = elements.next().ok_or_else(|| {
                E::from(TypeError::InvalidInput("missing array element".to_owned()))
            })?;
            items.push(match element {
                None => Datum::Null,
                Some(text) => parse_element(text)?,
            });
        }
    } else {
        for _ in 0..length {
            items.push(build_datum(elements, &dimensions[1..], parse_element)?);
        }
    }
    Ok(Datum::Array(items))
}

/// Writes a nested datum array literal.
fn write_datum_array(output: &mut impl fmt::Write, values: &[Datum]) -> fmt::Result {
    output.write_char('{')?;
    for (index, value) in values.iter().enumerate() {
        if index != 0 {
            output.write_char(',')?;
        }
        match value {
            Datum::Array(items) => write_datum_array(output, items)?,
            Datum::Null => output.write_str("NULL")?,
            other => {
                let text = other.to_string();
                write_quoted_element(output, &text)?;
            }
        }
    }
    output.write_char('}')
}

/// Writes a literal from dimensions and flat elements.
fn write_literal(
    output: &mut impl fmt::Write,
    dimensions: &[ArrayDimension],
    elements: &mut std::slice::Iter<'_, Option<String>>,
) -> fmt::Result {
    output.write_char('{')?;
    let Some(dimension) = dimensions.first() else {
        output.write_char('}')?;
        return Ok(());
    };
    let length = dimension.length();
    for index in 0..length {
        if index != 0 {
            output.write_char(',')?;
        }
        if dimensions.len() == 1 {
            match elements.next() {
                Some(Some(text)) => write_quoted_element(output, text)?,
                Some(None) => output.write_str("NULL")?,
                None => {}
            }
        } else {
            write_literal(output, &dimensions[1..], elements)?;
        }
    }
    output.write_char('}')
}

/// Writes an element, quoting and escaping it when necessary.
fn write_quoted_element(output: &mut impl fmt::Write, text: &str) -> fmt::Result {
    if needs_quotes(text) {
        output.write_char('"')?;
        for character in text.chars() {
            if character == '"' || character == '\\' {
                output.write_char('\\')?;
            }
            output.write_char(character)?;
        }
        output.write_char('"')
    } else {
        output.write_str(text)
    }
}

/// Returns whether an array element needs quoting.
fn needs_quotes(text: &str) -> bool {
    text.is_empty()
        || text.eq_ignore_ascii_case("NULL")
        || text.chars().any(|character| {
            matches!(
                character,
                '{' | '}' | '"' | '\\' | ',' | ' ' | '\t' | '\n' | '\r'
            )
        })
}

/// Builds an invalid array error.
fn invalid_array(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid array literal"))
}

/// Builds an unterminated element error.
fn unterminated_element() -> TypeError {
    TypeError::InvalidInput("unterminated quoted array element".to_owned())
}
