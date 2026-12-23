//! Text-search vectors.
//!
//! A [`TsVector`] is a sorted, deduplicated set of lexemes, each with optional
//! weighted positions. PostgreSQL text input such as
//! `'fat:1A cat:2,3B'` and `'cat' 'fat':2` is accepted.

use std::fmt;
use std::str::FromStr;

use crate::error::TypeError;

/// Maximum number of stored positions per lexeme.
pub const MAX_POSITIONS: usize = 256;

/// Maximum representable lexeme position.
pub const MAX_POSITION: u16 = 16_383;

/// A lexeme weight, from `A` (highest) through `D` (default).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Weight {
    /// Weight `A`.
    A,
    /// Weight `B`.
    B,
    /// Weight `C`.
    C,
    /// Weight `D`, the default.
    #[default]
    D,
}

impl Weight {
    /// Returns the single-letter PostgreSQL representation.
    pub const fn as_char(self) -> char {
        match self {
            Self::A => 'A',
            Self::B => 'B',
            Self::C => 'C',
            Self::D => 'D',
        }
    }

    /// Parses a single weight letter.
    pub fn parse(letter: char) -> Option<Self> {
        match letter {
            'A' | 'a' => Some(Self::A),
            'B' | 'b' => Some(Self::B),
            'C' | 'c' => Some(Self::C),
            'D' | 'd' => Some(Self::D),
            _ => None,
        }
    }
}

impl fmt::Display for Weight {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_char().to_string())
    }
}

/// A lexeme with its weighted positions.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TsLexeme {
    /// The lexeme text.
    pub word: String,
    /// Positions and weights, sorted and deduplicated.
    pub positions: Vec<(u16, Weight)>,
}

impl TsLexeme {
    /// Creates a lexeme with no positions.
    pub fn new(word: impl Into<String>) -> Self {
        Self {
            word: word.into(),
            positions: Vec::new(),
        }
    }
}

/// A sorted set of lexemes with optional positions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TsVector {
    lexemes: Vec<TsLexeme>,
}

impl TsVector {
    /// Creates an empty vector.
    pub const fn new() -> Self {
        Self {
            lexemes: Vec::new(),
        }
    }

    /// Parses PostgreSQL tsvector text.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for malformed text and
    /// [`TypeError::OutOfRange`] for invalid positions.
    pub fn parse(input: &str) -> Result<Self, TypeError> {
        let mut characters = input.chars().peekable();
        let mut lexemes = Vec::new();
        loop {
            while matches!(characters.peek(), Some(character) if character.is_whitespace()) {
                characters.next();
            }
            if characters.peek().is_none() {
                break;
            }
            let word = parse_word(&mut characters)?;
            if word.is_empty() {
                return Err(invalid_vector(input));
            }
            let mut positions = Vec::new();
            if characters.peek() == Some(&':') {
                characters.next();
                loop {
                    let position = parse_position(&mut characters)?;
                    let weight = match characters.peek().copied().and_then(Weight::parse) {
                        Some(weight) => {
                            characters.next();
                            weight
                        }
                        None => Weight::D,
                    };
                    positions.push((position, weight));
                    if characters.peek() == Some(&',') {
                        characters.next();
                    } else {
                        break;
                    }
                }
            }
            lexemes.push(TsLexeme { word, positions });
        }
        let mut vector = Self { lexemes };
        vector.normalize();
        Ok(vector)
    }

    /// Builds a vector from lexemes, normalizing order and positions.
    pub fn from_lexemes(lexemes: Vec<TsLexeme>) -> Self {
        let mut vector = Self { lexemes };
        vector.normalize();
        vector
    }

    /// Builds a vector from words with no positions.
    pub fn from_words(words: &[&str]) -> Self {
        let mut vector = Self {
            lexemes: words.iter().map(|word| TsLexeme::new(*word)).collect(),
        };
        vector.normalize();
        vector
    }

    /// Returns the sorted lexemes.
    pub fn lexemes(&self) -> &[TsLexeme] {
        &self.lexemes
    }

    /// Returns `true` when there are no lexemes.
    pub fn is_empty(&self) -> bool {
        self.lexemes.is_empty()
    }

    /// Returns the number of distinct lexemes.
    pub fn length(&self) -> usize {
        self.lexemes.len()
    }

    /// Concatenates two vectors, shifting the right positions by the maximum
    /// position in the left vector.
    pub fn concat(&self, other: &Self) -> Self {
        let shift = self.max_position();
        let mut lexemes = self.lexemes.clone();
        for lexeme in &other.lexemes {
            let mut lexeme = lexeme.clone();
            if shift > 0 {
                for (position, _) in &mut lexeme.positions {
                    *position = position.saturating_add(shift).min(MAX_POSITION);
                }
            }
            lexemes.push(lexeme);
        }
        let mut vector = Self { lexemes };
        vector.normalize();
        vector
    }

    /// Removes all positions, keeping the lexemes.
    pub fn strip(&self) -> Self {
        Self {
            lexemes: self
                .lexemes
                .iter()
                .map(|lexeme| TsLexeme {
                    word: lexeme.word.clone(),
                    positions: Vec::new(),
                })
                .collect(),
        }
    }

    /// Replaces every position weight with `weight`.
    pub fn setweight(&self, weight: Weight) -> Self {
        Self {
            lexemes: self
                .lexemes
                .iter()
                .map(|lexeme| TsLexeme {
                    word: lexeme.word.clone(),
                    positions: lexeme
                        .positions
                        .iter()
                        .map(|(position, _)| (*position, weight))
                        .collect(),
                })
                .collect(),
        }
    }

    /// Returns the largest stored position.
    fn max_position(&self) -> u16 {
        self.lexemes
            .iter()
            .flat_map(|lexeme| lexeme.positions.iter().map(|(position, _)| *position))
            .max()
            .unwrap_or(0)
    }

    /// Sorts, merges, and limits lexemes and positions.
    fn normalize(&mut self) {
        self.lexemes
            .sort_by(|left, right| left.word.cmp(&right.word));
        let mut merged: Vec<TsLexeme> = Vec::with_capacity(self.lexemes.len());
        for lexeme in self.lexemes.drain(..) {
            match merged.last_mut() {
                Some(last) if last.word == lexeme.word => {
                    last.positions.extend(lexeme.positions);
                }
                _ => merged.push(lexeme),
            }
        }
        for lexeme in &mut merged {
            lexeme.positions.sort();
            lexeme.positions.dedup();
            lexeme.positions.truncate(MAX_POSITIONS);
        }
        self.lexemes = merged;
    }
}

impl fmt::Display for TsVector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, lexeme) in self.lexemes.iter().enumerate() {
            if index != 0 {
                f.write_str(" ")?;
            }
            f.write_str("'")?;
            for character in lexeme.word.chars() {
                if character == '\'' || character == '\\' {
                    f.write_str("\\")?;
                }
                write!(f, "{character}")?;
            }
            f.write_str("'")?;
            if !lexeme.positions.is_empty() {
                f.write_str(":")?;
                for (position_index, (position, weight)) in lexeme.positions.iter().enumerate() {
                    if position_index != 0 {
                        f.write_str(",")?;
                    }
                    write!(f, "{position}")?;
                    if *weight != Weight::D {
                        write!(f, "{weight}")?;
                    }
                }
            }
        }
        Ok(())
    }
}

impl FromStr for TsVector {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Reads one lexeme word, quoted or unquoted.
fn parse_word(
    characters: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<String, TypeError> {
    if characters.peek() == Some(&'\'') {
        characters.next();
        let mut word = String::new();
        loop {
            match characters.next() {
                Some('\'') => {
                    if characters.peek() == Some(&'\'') {
                        characters.next();
                        word.push('\'');
                    } else {
                        break;
                    }
                }
                Some('\\') => match characters.next() {
                    Some(escaped) => word.push(escaped),
                    None => {
                        return Err(TypeError::InvalidInput(
                            "trailing backslash in tsvector lexeme".to_owned(),
                        ));
                    }
                },
                Some(character) => word.push(character),
                None => {
                    return Err(TypeError::InvalidInput(
                        "unterminated quoted tsvector lexeme".to_owned(),
                    ));
                }
            }
        }
        Ok(word)
    } else {
        let mut word = String::new();
        while let Some(&character) = characters.peek() {
            if character.is_whitespace() || character == ':' {
                break;
            }
            characters.next();
            if character == '\\' {
                match characters.next() {
                    Some(escaped) => word.push(escaped),
                    None => {
                        return Err(TypeError::InvalidInput(
                            "trailing backslash in tsvector lexeme".to_owned(),
                        ));
                    }
                }
            } else {
                word.push(character);
            }
        }
        Ok(word)
    }
}

/// Reads one position number.
fn parse_position(
    characters: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<u16, TypeError> {
    let mut digits = String::new();
    while matches!(characters.peek(), Some(character) if character.is_ascii_digit()) {
        digits.push(characters.next().unwrap_or('0'));
    }
    if digits.is_empty() {
        return Err(TypeError::InvalidInput(
            "expected a tsvector position".to_owned(),
        ));
    }
    let position: u16 = digits
        .parse()
        .map_err(|_| TypeError::OutOfRange("tsvector position".to_owned()))?;
    if !(1..=MAX_POSITION).contains(&position) {
        return Err(TypeError::OutOfRange(format!(
            "tsvector position {position}"
        )));
    }
    Ok(position)
}

/// Builds an invalid tsvector error.
fn invalid_vector(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid tsvector"))
}
