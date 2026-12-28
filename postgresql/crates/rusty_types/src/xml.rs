//! XML documents with a minimal well-formedness validator.
//!
//! [`Xml`] stores the original text and [`Xml::parse`] checks the document
//! structure: one root element, balanced and properly nested tags, quoted
//! attributes, valid entities, and well-formed comments, processing
//! instructions, and CDATA sections.

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::str::FromStr;

/// Maximum entity references accepted in one document.
pub const MAX_ENTITY_EXPANSIONS: usize = 10_000;

/// An XML well-formedness error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XmlError {
    /// Byte offset in the input.
    pub position: usize,
    /// Description of the problem.
    pub message: String,
}

impl fmt::Display for XmlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "XML error at byte {}: {}", self.position, self.message)
    }
}

impl Error for XmlError {}

/// An XML document stored as text.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Xml(String);

impl Xml {
    /// Validates and stores an XML document.
    ///
    /// # Errors
    ///
    /// Returns [`XmlError`] when the document is not well formed.
    pub fn parse(input: &str) -> Result<Self, XmlError> {
        let mut parser = XmlParser {
            input,
            position: 0,
            entity_count: 0,
            namespaces: Vec::new(),
        };
        parser.parse_document()?;
        Ok(Self(input.to_owned()))
    }

    /// Validates and stores XML content.
    ///
    /// Unlike [`Xml::parse`], this accepts XML content without requiring a
    /// single root element: character data, comments, processing
    /// instructions, CDATA sections and any number of elements are allowed,
    /// matching PostgreSQL's `xmloption = content` parsing mode.
    ///
    /// # Errors
    ///
    /// Returns [`XmlError`] when the content is not well formed.
    pub fn from_content(input: &str) -> Result<Self, XmlError> {
        let mut parser = XmlParser {
            input,
            position: 0,
            entity_count: 0,
            namespaces: Vec::new(),
        };
        parser.parse_content()?;
        Ok(Self(input.to_owned()))
    }

    /// Returns the document text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes this value and returns the document text.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for Xml {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Xml {
    type Err = XmlError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Normalizes literal whitespace in an attribute value.
///
/// Carriage-return/line-feed pairs, tabs, and newlines become single spaces.
/// Entity and character references are not expanded.
pub fn normalize_attribute_value(raw: &str) -> String {
    let mut output = String::with_capacity(raw.len());
    let mut characters = raw.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\r' => {
                if characters.peek() == Some(&'\n') {
                    characters.next();
                }
                output.push(' ');
            }
            '\n' | '\t' => output.push(' '),
            character => output.push(character),
        }
    }
    output
}

/// Validates a document in the style of `xmlparse(document ...)`.
///
/// # Errors
///
/// Returns [`XmlError`] when the document is not well formed.
pub fn xmlparse_document(input: &str) -> Result<Xml, XmlError> {
    Xml::parse(input)
}

/// Returns whether `input` is a well-formed XML document.
pub fn xml_is_well_formed(input: &str) -> bool {
    Xml::parse(input).is_ok()
}

/// A minimal XML document parser.
struct XmlParser<'a> {
    input: &'a str,
    position: usize,
    entity_count: usize,
    namespaces: Vec<HashMap<String, String>>,
}

impl XmlParser<'_> {
    /// Builds an error at the current position.
    fn error(&self, message: impl Into<String>) -> XmlError {
        XmlError {
            position: self.position,
            message: message.into(),
        }
    }

    /// Returns the unconsumed input.
    fn rest(&self) -> &str {
        &self.input[self.position..]
    }

    /// Returns whether the remaining input starts with `text`.
    fn starts_with(&self, text: &str) -> bool {
        self.rest().starts_with(text)
    }

    /// Consumes `text` when present.
    fn consume(&mut self, text: &str) -> bool {
        if self.starts_with(text) {
            self.position += text.len();
            true
        } else {
            false
        }
    }

    /// Consumes one character.
    fn next_char(&mut self) -> Option<char> {
        let character = self.rest().chars().next()?;
        self.position += character.len_utf8();
        Some(character)
    }

    /// Skips XML whitespace.
    fn skip_whitespace(&mut self) {
        while matches!(self.rest().chars().next(), Some(' ' | '\t' | '\n' | '\r')) {
            self.position += 1;
        }
    }

    /// Parses a complete document.
    fn parse_document(&mut self) -> Result<(), XmlError> {
        self.consume("\u{feff}");
        self.skip_misc()?;
        if !self.starts_with("<") || self.starts_with("</") {
            return Err(self.error("expected a root element"));
        }
        self.parse_element()?;
        self.skip_misc()?;
        if !self.rest().is_empty() {
            if self.starts_with("<") {
                return Err(self.error("multiple root elements"));
            }
            return Err(self.error("unexpected content after the root element"));
        }
        Ok(())
    }

    /// Parses a sequence of XML content nodes without requiring a root element.
    fn parse_content(&mut self) -> Result<(), XmlError> {
        loop {
            self.skip_whitespace();
            if self.rest().is_empty() {
                return Ok(());
            }
            if self.starts_with("<!--") {
                self.parse_comment()?;
            } else if self.starts_with("<![CDATA[") {
                self.parse_cdata()?;
            } else if self.starts_with("<?") {
                self.parse_processing_instruction()?;
            } else if self.starts_with("</") {
                return Err(self.error("unexpected closing tag"));
            } else if self.starts_with("<") {
                self.parse_element()?;
            } else {
                self.parse_text()?;
            }
        }
    }

    /// Skips whitespace, comments, and processing instructions.
    fn skip_misc(&mut self) -> Result<(), XmlError> {
        loop {
            self.skip_whitespace();
            if self.starts_with("<!--") {
                self.parse_comment()?;
            } else if self.starts_with("<?") {
                self.parse_processing_instruction()?;
            } else {
                return Ok(());
            }
        }
    }

    /// Parses one element, including its content.
    fn parse_element(&mut self) -> Result<(), XmlError> {
        if !self.consume("<") {
            return Err(self.error("expected '<'"));
        }
        let name = self.parse_name()?;
        let mut attributes: Vec<(String, String)> = Vec::new();
        loop {
            self.skip_whitespace();
            if self.consume("/>") {
                self.enter_namespaces(&name, &attributes)?;
                self.namespaces.pop();
                return Ok(());
            }
            if self.consume(">") {
                break;
            }
            let attribute = self.parse_name()?;
            if attributes
                .iter()
                .any(|(existing, _)| existing == &attribute)
            {
                return Err(self.error(format!("duplicate attribute {attribute:?}")));
            }
            self.skip_whitespace();
            if !self.consume("=") {
                return Err(self.error("expected '=' after attribute name"));
            }
            self.skip_whitespace();
            let value = self.parse_attribute_value()?;
            attributes.push((attribute, value));
        }
        self.enter_namespaces(&name, &attributes)?;
        loop {
            if self.consume("</") {
                let closing = self.parse_name()?;
                if closing != name {
                    return Err(
                        self.error(format!("closing tag </{closing}> does not match <{name}>"))
                    );
                }
                self.skip_whitespace();
                if !self.consume(">") {
                    return Err(self.error("expected '>' after closing tag"));
                }
                self.namespaces.pop();
                return Ok(());
            }
            if self.starts_with("<!--") {
                self.parse_comment()?;
            } else if self.starts_with("<![CDATA[") {
                self.parse_cdata()?;
            } else if self.starts_with("<?") {
                self.parse_processing_instruction()?;
            } else if self.starts_with("<") {
                self.parse_element()?;
            } else if self.rest().is_empty() {
                return Err(self.error(format!("unclosed element <{name}>")));
            } else {
                self.parse_text()?;
            }
        }
    }

    /// Parses an XML name.
    fn parse_name(&mut self) -> Result<String, XmlError> {
        let mut name = String::new();
        let Some(first) = self.rest().chars().next() else {
            return Err(self.error("expected a name"));
        };
        if !(first.is_alphabetic() || first == '_' || first == ':') {
            return Err(self.error("invalid name start character"));
        }
        name.push(first);
        self.position += first.len_utf8();
        while let Some(character) = self.rest().chars().next() {
            if character.is_alphanumeric() || matches!(character, '-' | '.' | '_' | ':') {
                name.push(character);
                self.position += character.len_utf8();
            } else {
                break;
            }
        }
        Ok(name)
    }

    /// Enters an element's namespace scope and validates prefixes.
    fn enter_namespaces(
        &mut self,
        name: &str,
        attributes: &[(String, String)],
    ) -> Result<(), XmlError> {
        let mut scope = HashMap::new();
        for (attribute, value) in attributes {
            if attribute == "xmlns" {
                scope.insert(String::new(), value.clone());
            } else if let Some(prefix) = attribute.strip_prefix("xmlns:") {
                scope.insert(prefix.to_owned(), value.clone());
            }
        }
        self.namespaces.push(scope);
        if let Some((prefix, _)) = name.split_once(':') {
            if prefix == "xmlns" {
                return Err(self.error("'xmlns' cannot be an element prefix"));
            }
            if !self.prefix_declared(prefix) {
                return Err(self.error(format!("namespace prefix {prefix:?} is not declared")));
            }
        }
        for (attribute, _) in attributes {
            if attribute == "xmlns" || attribute.starts_with("xmlns:") {
                continue;
            }
            if let Some((prefix, _)) = attribute.split_once(':') {
                if !self.prefix_declared(prefix) {
                    return Err(self.error(format!("namespace prefix {prefix:?} is not declared")));
                }
            }
        }
        Ok(())
    }

    /// Returns whether a namespace prefix is in scope.
    fn prefix_declared(&self, prefix: &str) -> bool {
        if prefix == "xml" {
            return true;
        }
        self.namespaces.iter().rev().any(|scope| {
            scope
                .get(prefix)
                .is_some_and(|namespace| !namespace.is_empty())
        })
    }

    /// Parses and normalizes a quoted attribute value.
    fn parse_attribute_value(&mut self) -> Result<String, XmlError> {
        let quote = match self.rest().chars().next() {
            Some(quote @ ('"' | '\'')) => quote,
            _ => return Err(self.error("attribute value must be quoted")),
        };
        self.position += 1;
        let mut value = String::new();
        loop {
            let Some(character) = self.next_char() else {
                return Err(self.error("unterminated attribute value"));
            };
            if character == quote {
                return Ok(value);
            }
            if character == '<' {
                return Err(self.error("'<' is not allowed in an attribute value"));
            }
            if character == '&' {
                value.push(self.parse_entity()?);
                continue;
            }
            if !is_xml_char(character) {
                return Err(self.error("invalid character in attribute value"));
            }
            match character {
                '\r' => {
                    if self.rest().starts_with('\n') {
                        self.position += 1;
                    }
                    value.push(' ');
                }
                '\n' | '\t' => value.push(' '),
                character => value.push(character),
            }
        }
    }

    /// Parses character data.
    fn parse_text(&mut self) -> Result<(), XmlError> {
        while let Some(character) = self.rest().chars().next() {
            if character == '<' {
                break;
            }
            if character == '&' {
                self.position += 1;
                self.parse_entity()?;
                continue;
            }
            if character == ']' && self.starts_with("]]>") {
                return Err(self.error("']]>' is not allowed in character data"));
            }
            if !is_xml_char(character) {
                return Err(self.error("invalid character in text"));
            }
            self.position += character.len_utf8();
        }
        Ok(())
    }

    /// Parses an entity reference after its leading `&`.
    fn parse_entity(&mut self) -> Result<char, XmlError> {
        let start = self.position;
        self.entity_count += 1;
        if self.entity_count > MAX_ENTITY_EXPANSIONS {
            return Err(XmlError {
                position: start,
                message: format!("entity expansion limit of {MAX_ENTITY_EXPANSIONS} exceeded"),
            });
        }
        let mut name = String::new();
        loop {
            let Some(character) = self.next_char() else {
                return Err(self.error("unterminated entity reference"));
            };
            if character == ';' {
                break;
            }
            if name.len() > 32 || character.is_whitespace() || character == '<' {
                return Err(XmlError {
                    position: start,
                    message: "invalid entity reference".to_owned(),
                });
            }
            name.push(character);
        }
        let expanded = match name.as_str() {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => {
                if let Some(digits) = name.strip_prefix('#') {
                    let code = if let Some(hex) = digits
                        .strip_prefix('x')
                        .or_else(|| digits.strip_prefix('X'))
                    {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        digits.parse::<u32>().ok()
                    };
                    code.and_then(char::from_u32)
                        .filter(|character| is_xml_char(*character))
                } else {
                    None
                }
            }
        };
        expanded.ok_or_else(|| XmlError {
            position: start,
            message: format!("unknown entity &{name};"),
        })
    }

    /// Parses a comment.
    fn parse_comment(&mut self) -> Result<(), XmlError> {
        self.consume("<!--");
        loop {
            if self.consume("-->") {
                return Ok(());
            }
            if self.starts_with("--") {
                return Err(self.error("'--' is not allowed in a comment"));
            }
            if self.next_char().is_none() {
                return Err(self.error("unterminated comment"));
            }
        }
    }

    /// Parses a CDATA section.
    fn parse_cdata(&mut self) -> Result<(), XmlError> {
        self.consume("<![CDATA[");
        loop {
            if self.consume("]]>") {
                return Ok(());
            }
            if self.next_char().is_none() {
                return Err(self.error("unterminated CDATA section"));
            }
        }
    }

    /// Parses a processing instruction.
    fn parse_processing_instruction(&mut self) -> Result<(), XmlError> {
        self.consume("<?");
        let target = self.parse_name()?;
        if target.eq_ignore_ascii_case("xml") && self.position > 5 {
            return Err(self.error("XML declaration is only allowed at the start"));
        }
        loop {
            if self.consume("?>") {
                return Ok(());
            }
            if self.next_char().is_none() {
                return Err(self.error("unterminated processing instruction"));
            }
        }
    }
}

/// Returns whether `character` is allowed in XML 1.0 content.
fn is_xml_char(character: char) -> bool {
    matches!(character, '\t' | '\n' | '\r')
        || ('\u{20}'..='\u{d7ff}').contains(&character)
        || ('\u{e000}'..='\u{fffd}').contains(&character)
        || ('\u{10000}'..='\u{10ffff}').contains(&character)
}
