//! Text-search queries.
//!
//! [`TsQuery`] is a boolean and phrase AST over weighted lexemes. It parses
//! PostgreSQL syntax such as `fat & cat`, `!dog`, `a | b`, `foo <-> bar`,
//! `foo <2> bar`, parentheses, and weight restrictions like `foo:AB`.
//!
//! Matching a [`TsVector`] implements `@@` semantics. Lexeme lookup uses the
//! vector's sorted lexeme list, and phrase matching compares stored positions
//! rather than expanding position ranges. A phrase distance is the maximum
//! allowed positive offset between the left and right positions.

use std::fmt;
use std::str::FromStr;

use crate::error::TypeError;
use crate::tsvector::{TsVector, Weight};

/// A query lexeme with optional weight restrictions and prefix matching.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TsQueryLexeme {
    /// The lexeme text.
    pub word: String,
    /// Allowed weights, sorted and deduplicated. Empty means any weight.
    pub weights: Vec<Weight>,
    /// Whether the lexeme matches by prefix.
    pub prefix: bool,
}

impl TsQueryLexeme {
    /// Creates an unrestricted lexeme.
    pub fn new(word: impl Into<String>) -> Self {
        Self {
            word: word.into(),
            weights: Vec::new(),
            prefix: false,
        }
    }
}

/// A text-search query.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TsQuery {
    /// The empty query, which matches nothing.
    Empty,
    /// A single lexeme.
    Lexeme(TsQueryLexeme),
    /// Both operands must match.
    And(Box<TsQuery>, Box<TsQuery>),
    /// Either operand must match.
    Or(Box<TsQuery>, Box<TsQuery>),
    /// The operand must not match.
    Not(Box<TsQuery>),
    /// Ordered phrase: `left` must occur at most `distance` positions before
    /// `right`.
    Phrase {
        /// Maximum positive offset between positions.
        distance: u16,
        /// Left operand.
        left: Box<TsQuery>,
        /// Right operand.
        right: Box<TsQuery>,
    },
}

impl TsQuery {
    /// Parses PostgreSQL tsquery text.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for malformed syntax.
    pub fn parse(input: &str) -> Result<Self, TypeError> {
        let tokens = tokenize(input)?;
        if tokens.is_empty() {
            return Ok(Self::Empty);
        }
        let mut parser = Parser {
            tokens: &tokens,
            position: 0,
        };
        let query = parser.parse_or()?;
        if parser.position != tokens.len() {
            return Err(TypeError::InvalidInput(
                "unexpected token after tsquery".to_owned(),
            ));
        }
        Ok(query)
    }

    /// Returns `true` for the empty query.
    pub const fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    /// Evaluates this query against a vector (`@@` semantics).
    pub fn matches(&self, vector: &TsVector) -> bool {
        match self {
            Self::Empty => false,
            Self::Lexeme(lexeme) => lexeme_matches(lexeme, vector),
            Self::And(left, right) => left.matches(vector) && right.matches(vector),
            Self::Or(left, right) => left.matches(vector) || right.matches(vector),
            Self::Not(operand) => !operand.matches(vector),
            Self::Phrase { .. } => self
                .positions(vector)
                .is_some_and(|positions| !positions.is_empty()),
        }
    }

    /// Returns matching positions when the query has a position-bearing
    /// evaluation.
    fn positions(&self, vector: &TsVector) -> Option<Vec<u16>> {
        match self {
            Self::Empty => Some(Vec::new()),
            Self::Lexeme(lexeme) => lexeme_positions(lexeme, vector),
            Self::And(left, right) => {
                let left = left.positions(vector)?;
                let right = right.positions(vector)?;
                Some(intersection(&left, &right))
            }
            Self::Or(left, right) => {
                let left = left.positions(vector)?;
                let right = right.positions(vector)?;
                Some(union(&left, &right))
            }
            Self::Not(_) => None,
            Self::Phrase {
                distance,
                left,
                right,
            } => {
                let left = left.positions(vector)?;
                let right = right.positions(vector)?;
                let mut positions = Vec::new();
                for right_position in right {
                    if left.iter().any(|left_position| {
                        right_position > *left_position
                            && right_position - *left_position <= *distance
                    }) {
                        positions.push(right_position);
                    }
                }
                positions.sort_unstable();
                positions.dedup();
                Some(positions)
            }
        }
    }

    /// Returns this query with every lexeme lowercased.
    fn lowercase(self) -> Self {
        match self {
            Self::Lexeme(mut lexeme) => {
                lexeme.word = lexeme.word.to_lowercase();
                Self::Lexeme(lexeme)
            }
            Self::And(left, right) => {
                Self::And(Box::new(left.lowercase()), Box::new(right.lowercase()))
            }
            Self::Or(left, right) => {
                Self::Or(Box::new(left.lowercase()), Box::new(right.lowercase()))
            }
            Self::Not(operand) => Self::Not(Box::new(operand.lowercase())),
            Self::Phrase {
                distance,
                left,
                right,
            } => Self::Phrase {
                distance,
                left: Box::new(left.lowercase()),
                right: Box::new(right.lowercase()),
            },
            Self::Empty => Self::Empty,
        }
    }

    /// Returns the operator precedence used for display.
    fn precedence(&self) -> u8 {
        match self {
            Self::Empty => 0,
            Self::Or(_, _) => 1,
            Self::And(_, _) => 2,
            Self::Phrase { .. } => 3,
            Self::Not(_) => 4,
            Self::Lexeme(_) => 5,
        }
    }
}

impl fmt::Display for TsQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => Ok(()),
            Self::Lexeme(lexeme) => {
                f.write_str("'")?;
                for character in lexeme.word.chars() {
                    if character == '\'' || character == '\\' {
                        f.write_str("\\")?;
                    }
                    write!(f, "{character}")?;
                }
                f.write_str("'")?;
                if !lexeme.weights.is_empty() || lexeme.prefix {
                    f.write_str(":")?;
                    for weight in &lexeme.weights {
                        write!(f, "{weight}")?;
                    }
                    if lexeme.prefix {
                        f.write_str("*")?;
                    }
                }
                Ok(())
            }
            Self::And(left, right) => {
                write_query_child(f, left, 2, false)?;
                f.write_str(" & ")?;
                write_query_child(f, right, 2, true)
            }
            Self::Or(left, right) => {
                write_query_child(f, left, 1, false)?;
                f.write_str(" | ")?;
                write_query_child(f, right, 1, true)
            }
            Self::Not(operand) => {
                f.write_str("!")?;
                write_query_child(f, operand, 4, false)
            }
            Self::Phrase {
                distance,
                left,
                right,
            } => {
                write_query_child(f, left, 3, false)?;
                if *distance == 1 {
                    f.write_str(" <-> ")?;
                } else {
                    write!(f, " <{distance}> ")?;
                }
                write_query_child(f, right, 3, true)
            }
        }
    }
}

impl FromStr for TsQuery {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Writes a child, parenthesizing it when its precedence is too low.
fn write_query_child(
    f: &mut fmt::Formatter<'_>,
    child: &TsQuery,
    parent_precedence: u8,
    right_side: bool,
) -> fmt::Result {
    let precedence = child.precedence();
    let needs_parentheses = precedence < parent_precedence
        || (right_side && precedence == parent_precedence && parent_precedence == 3);
    if needs_parentheses {
        write!(f, "({child})")
    } else {
        write!(f, "{child}")
    }
}

/// A token in tsquery text.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Lexeme(TsQueryLexeme),
    And,
    Or,
    Not,
    Phrase(u16),
    LeftParen,
    RightParen,
}

/// Splits tsquery text into tokens.
fn tokenize(input: &str) -> Result<Vec<Token>, TypeError> {
    let mut tokens = Vec::new();
    let mut characters = input.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            character if character.is_whitespace() => {}
            '&' => tokens.push(Token::And),
            '|' => tokens.push(Token::Or),
            '!' => tokens.push(Token::Not),
            '(' => tokens.push(Token::LeftParen),
            ')' => tokens.push(Token::RightParen),
            '<' => {
                let mut inner = String::new();
                loop {
                    match characters.next() {
                        Some('>') => break,
                        Some(character) => inner.push(character),
                        None => {
                            return Err(TypeError::InvalidInput(
                                "unterminated phrase operator".to_owned(),
                            ));
                        }
                    }
                }
                let distance = if inner == "-" {
                    1
                } else {
                    let distance: u16 = inner.parse().map_err(|_| {
                        TypeError::InvalidInput(format!("invalid phrase distance {inner:?}"))
                    })?;
                    if distance == 0 {
                        return Err(TypeError::InvalidInput(
                            "phrase distance must be positive".to_owned(),
                        ));
                    }
                    distance
                };
                tokens.push(Token::Phrase(distance));
            }
            '\'' => {
                let word = parse_quoted_word(&mut characters)?;
                let mut lexeme = TsQueryLexeme::new(word);
                parse_modifiers(&mut characters, &mut lexeme)?;
                tokens.push(Token::Lexeme(lexeme));
            }
            _ => {
                let mut raw = String::new();
                raw.push(character);
                while let Some(&next) = characters.peek() {
                    if next.is_whitespace()
                        || matches!(next, '&' | '|' | '!' | '(' | ')' | '<' | '>')
                    {
                        break;
                    }
                    raw.push(next);
                    characters.next();
                }
                tokens.push(Token::Lexeme(parse_lexeme_token(&raw)?));
            }
        }
    }
    Ok(tokens)
}

/// Parses a quoted lexeme word.
fn parse_quoted_word(
    characters: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<String, TypeError> {
    let mut word = String::new();
    loop {
        match characters.next() {
            Some('\'') => {
                if characters.peek() == Some(&'\'') {
                    characters.next();
                    word.push('\'');
                } else {
                    return Ok(word);
                }
            }
            Some('\\') => match characters.next() {
                Some(escaped) => word.push(escaped),
                None => {
                    return Err(TypeError::InvalidInput(
                        "trailing backslash in tsquery lexeme".to_owned(),
                    ));
                }
            },
            Some(character) => word.push(character),
            None => {
                return Err(TypeError::InvalidInput(
                    "unterminated quoted tsquery lexeme".to_owned(),
                ));
            }
        }
    }
}

/// Parses `:AB*` style modifiers.
fn parse_modifiers(
    characters: &mut std::iter::Peekable<std::str::Chars<'_>>,
    lexeme: &mut TsQueryLexeme,
) -> Result<(), TypeError> {
    if characters.peek() != Some(&':') {
        return Ok(());
    }
    characters.next();
    let mut modifiers = String::new();
    while let Some(&character) = characters.peek() {
        if character.is_whitespace() || matches!(character, '&' | '|' | '!' | '(' | ')' | '<' | '>')
        {
            break;
        }
        modifiers.push(character);
        characters.next();
    }
    apply_modifiers(lexeme, &modifiers)
}

/// Parses an unquoted lexeme token such as `foo:AB*`.
fn parse_lexeme_token(raw: &str) -> Result<TsQueryLexeme, TypeError> {
    let (word, modifiers) = match raw.split_once(':') {
        Some((word, modifiers)) => (word, Some(modifiers)),
        None => (raw, None),
    };
    if word.is_empty() {
        return Err(TypeError::InvalidInput("empty tsquery lexeme".to_owned()));
    }
    let mut lexeme = TsQueryLexeme::new(word);
    if let Some(modifiers) = modifiers {
        apply_modifiers(&mut lexeme, modifiers)?;
    }
    Ok(lexeme)
}

/// Applies weight and prefix modifiers.
fn apply_modifiers(lexeme: &mut TsQueryLexeme, modifiers: &str) -> Result<(), TypeError> {
    for character in modifiers.chars() {
        if character == '*' {
            lexeme.prefix = true;
        } else if let Some(weight) = Weight::parse(character) {
            lexeme.weights.push(weight);
        } else {
            return Err(TypeError::InvalidInput(format!(
                "invalid tsquery modifier {character:?}"
            )));
        }
    }
    lexeme.weights.sort();
    lexeme.weights.dedup();
    Ok(())
}

/// Recursive-descent tsquery parser.
struct Parser<'a> {
    tokens: &'a [Token],
    position: usize,
}

impl Parser<'_> {
    /// Returns the next token without consuming it.
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.position)
    }

    /// Consumes the next token.
    fn advance(&mut self) -> Option<&Token> {
        let token = self.tokens.get(self.position);
        if token.is_some() {
            self.position += 1;
        }
        token
    }

    /// Parses an OR expression.
    fn parse_or(&mut self) -> Result<TsQuery, TypeError> {
        let mut query = self.parse_and()?;
        while matches!(self.peek(), Some(Token::Or)) {
            self.advance();
            let right = self.parse_and()?;
            query = TsQuery::Or(Box::new(query), Box::new(right));
        }
        Ok(query)
    }

    /// Parses an AND expression.
    fn parse_and(&mut self) -> Result<TsQuery, TypeError> {
        let mut query = self.parse_phrase()?;
        while matches!(self.peek(), Some(Token::And)) {
            self.advance();
            let right = self.parse_phrase()?;
            query = TsQuery::And(Box::new(query), Box::new(right));
        }
        Ok(query)
    }

    /// Parses a phrase expression.
    fn parse_phrase(&mut self) -> Result<TsQuery, TypeError> {
        let mut query = self.parse_not()?;
        while let Some(Token::Phrase(distance)) = self.peek().cloned() {
            self.advance();
            let right = self.parse_not()?;
            query = TsQuery::Phrase {
                distance,
                left: Box::new(query),
                right: Box::new(right),
            };
        }
        Ok(query)
    }

    /// Parses a NOT expression.
    fn parse_not(&mut self) -> Result<TsQuery, TypeError> {
        if matches!(self.peek(), Some(Token::Not)) {
            self.advance();
            let operand = self.parse_not()?;
            Ok(TsQuery::Not(Box::new(operand)))
        } else {
            self.parse_primary()
        }
    }

    /// Parses a parenthesized expression or lexeme.
    fn parse_primary(&mut self) -> Result<TsQuery, TypeError> {
        match self.advance() {
            Some(Token::Lexeme(lexeme)) => Ok(TsQuery::Lexeme(lexeme.clone())),
            Some(Token::LeftParen) => {
                let query = self.parse_or()?;
                if !matches!(self.advance(), Some(Token::RightParen)) {
                    return Err(TypeError::InvalidInput(
                        "expected ')' in tsquery".to_owned(),
                    ));
                }
                Ok(query)
            }
            Some(token) => Err(TypeError::InvalidInput(format!(
                "unexpected tsquery token {token:?}"
            ))),
            None => Err(TypeError::InvalidInput(
                "unexpected end of tsquery".to_owned(),
            )),
        }
    }
}

/// Splits text into lowercase alphanumeric words, dropping stopwords.
///
/// The default conversion functions use an empty stopword list.
pub fn simple_words(input: &str, stopwords: &[&str]) -> Vec<String> {
    input
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .filter(|word| !stopwords.iter().any(|stopword| stopword == word))
        .collect()
}

/// Converts text to an AND query of its words.
pub fn plainto_tsquery(input: &str) -> TsQuery {
    plainto_tsquery_with_stopwords(input, &[])
}

/// Converts text to an AND query with an explicit stopword list.
pub fn plainto_tsquery_with_stopwords(input: &str, stopwords: &[&str]) -> TsQuery {
    combine_words(simple_words(input, stopwords), false)
}

/// Converts text to a phrase query of adjacent words.
pub fn phraseto_tsquery(input: &str) -> TsQuery {
    phraseto_tsquery_with_stopwords(input, &[])
}

/// Converts text to a phrase query with an explicit stopword list.
pub fn phraseto_tsquery_with_stopwords(input: &str, stopwords: &[&str]) -> TsQuery {
    combine_words(simple_words(input, stopwords), true)
}

/// Parses operator syntax, normalizing lexemes to lowercase.
///
/// When the input contains no tsquery operators it is treated like
/// [`plainto_tsquery`]. The default stopword list is empty.
///
/// # Errors
///
/// Returns [`TypeError::InvalidInput`] for malformed operator syntax.
pub fn to_tsquery(input: &str) -> Result<TsQuery, TypeError> {
    to_tsquery_with_stopwords(input, &[])
}

/// Parses operator syntax with an explicit stopword list.
///
/// # Errors
///
/// Returns [`TypeError::InvalidInput`] for malformed operator syntax.
pub fn to_tsquery_with_stopwords(input: &str, stopwords: &[&str]) -> Result<TsQuery, TypeError> {
    let has_operators = input.chars().any(|character| {
        matches!(
            character,
            '&' | '|' | '!' | '<' | '>' | '(' | ')' | ':' | '*'
        )
    });
    if has_operators {
        Ok(TsQuery::parse(input)?.lowercase())
    } else {
        Ok(plainto_tsquery_with_stopwords(input, stopwords))
    }
}

/// Combines words into an AND or phrase query.
fn combine_words(words: Vec<String>, phrase: bool) -> TsQuery {
    let mut words = words.into_iter();
    let Some(first) = words.next() else {
        return TsQuery::Empty;
    };
    let mut query = TsQuery::Lexeme(TsQueryLexeme::new(first));
    for word in words {
        let next = TsQuery::Lexeme(TsQueryLexeme::new(word));
        query = if phrase {
            TsQuery::Phrase {
                distance: 1,
                left: Box::new(query),
                right: Box::new(next),
            }
        } else {
            TsQuery::And(Box::new(query), Box::new(next))
        };
    }
    query
}

/// Returns whether a lexeme query matches a vector.
fn lexeme_matches(lexeme: &TsQueryLexeme, vector: &TsVector) -> bool {
    let mut found = false;
    for candidate in matching_lexemes(&lexeme.word, lexeme.prefix, vector) {
        found = true;
        if lexeme.weights.is_empty()
            || candidate
                .positions
                .iter()
                .any(|(_, weight)| lexeme.weights.contains(weight))
        {
            return true;
        }
    }
    found && lexeme.weights.is_empty()
}

/// Returns the positions matching a lexeme query.
fn lexeme_positions(lexeme: &TsQueryLexeme, vector: &TsVector) -> Option<Vec<u16>> {
    let mut found = false;
    let mut positions = Vec::new();
    for candidate in matching_lexemes(&lexeme.word, lexeme.prefix, vector) {
        found = true;
        for (position, weight) in &candidate.positions {
            if lexeme.weights.is_empty() || lexeme.weights.contains(weight) {
                positions.push(*position);
            }
        }
    }
    positions.sort_unstable();
    positions.dedup();
    if found { Some(positions) } else { None }
}

/// Iterates vector lexemes matching an exact word or prefix.
fn matching_lexemes<'a>(
    word: &'a str,
    prefix: bool,
    vector: &'a TsVector,
) -> impl Iterator<Item = &'a crate::tsvector::TsLexeme> {
    vector.lexemes().iter().filter(move |lexeme| {
        if prefix {
            lexeme.word.starts_with(word)
        } else {
            lexeme.word == word
        }
    })
}

/// Returns the sorted intersection of two position lists.
fn intersection(left: &[u16], right: &[u16]) -> Vec<u16> {
    let mut result = Vec::new();
    let (mut left_index, mut right_index) = (0, 0);
    while left_index < left.len() && right_index < right.len() {
        match left[left_index].cmp(&right[right_index]) {
            std::cmp::Ordering::Less => left_index += 1,
            std::cmp::Ordering::Greater => right_index += 1,
            std::cmp::Ordering::Equal => {
                result.push(left[left_index]);
                left_index += 1;
                right_index += 1;
            }
        }
    }
    result
}

/// Returns the sorted union of two position lists.
fn union(left: &[u16], right: &[u16]) -> Vec<u16> {
    let mut result = Vec::with_capacity(left.len() + right.len());
    result.extend_from_slice(left);
    result.extend_from_slice(right);
    result.sort_unstable();
    result.dedup();
    result
}
