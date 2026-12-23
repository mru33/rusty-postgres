//! GIN-style token indexes over text chunks and boolean token queries.

use std::collections::{BTreeMap, BTreeSet};

use crate::column::Reader;
use crate::error::TableError;
use crate::varint::write_u64;

/// Splits text into lowercase alphanumeric tokens.
#[must_use]
pub fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for character in text.chars() {
        if character.is_alphanumeric() {
            for lower in character.to_lowercase() {
                current.push(lower);
            }
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// A boolean query over tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenQuery {
    /// One token.
    Token(String),
    /// Every child must match.
    And(Vec<TokenQuery>),
    /// At least one child must match.
    Or(Vec<TokenQuery>),
    /// The child must not match.
    Not(Box<TokenQuery>),
}

impl TokenQuery {
    /// Builds a token query from text, tokenizing it first.
    #[must_use]
    pub fn token(text: &str) -> Self {
        Self::Token(text.to_lowercase())
    }

    /// Builds an `AND`.
    #[must_use]
    pub fn and(children: impl IntoIterator<Item = Self>) -> Self {
        Self::And(children.into_iter().collect())
    }

    /// Builds an `OR`.
    #[must_use]
    pub fn or(children: impl IntoIterator<Item = Self>) -> Self {
        Self::Or(children.into_iter().collect())
    }

    /// Builds a `NOT`.
    #[must_use]
    pub fn negate(child: Self) -> Self {
        Self::Not(Box::new(child))
    }

    /// Evaluates the query against one text value.
    #[must_use]
    pub fn matches(&self, text: &str) -> bool {
        let tokens: BTreeSet<String> = tokenize(text).into_iter().collect();
        self.matches_tokens(&tokens)
    }

    fn matches_tokens(&self, tokens: &BTreeSet<String>) -> bool {
        match self {
            Self::Token(token) => tokens.contains(token),
            Self::And(children) => children.iter().all(|child| child.matches_tokens(tokens)),
            Self::Or(children) => children.iter().any(|child| child.matches_tokens(tokens)),
            Self::Not(child) => !child.matches_tokens(tokens),
        }
    }
}

/// Inverted token index for one text chunk.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TokenIndex {
    rows: u32,
    postings: BTreeMap<String, Vec<u32>>,
}

impl TokenIndex {
    /// Builds an index from `(row position, text)` pairs.
    #[must_use]
    pub fn build(rows: u32, values: impl IntoIterator<Item = (u32, String)>) -> Self {
        let mut postings: BTreeMap<String, Vec<u32>> = BTreeMap::new();
        for (row, text) in values {
            let mut seen = BTreeSet::new();
            for token in tokenize(&text) {
                if seen.insert(token.clone()) {
                    postings.entry(token).or_default().push(row);
                }
            }
        }
        for rows in postings.values_mut() {
            rows.sort_unstable();
            rows.dedup();
        }
        Self { rows, postings }
    }

    /// Number of rows covered by the index.
    #[must_use]
    pub fn rows(&self) -> u32 {
        self.rows
    }

    /// Number of distinct tokens.
    #[must_use]
    pub fn token_count(&self) -> usize {
        self.postings.len()
    }

    /// Rows containing `token`.
    #[must_use]
    pub fn posting(&self, token: &str) -> &[u32] {
        self.postings.get(token).map_or(&[], Vec::as_slice)
    }

    /// Returns `false` only when the chunk cannot contain a matching row.
    #[must_use]
    pub fn may_match(&self, query: &TokenQuery) -> bool {
        if self.rows == 0 {
            return true;
        }
        self.may_match_inner(query)
    }

    fn may_match_inner(&self, query: &TokenQuery) -> bool {
        match query {
            TokenQuery::Token(token) => !self.posting(token).is_empty(),
            TokenQuery::And(children) => children.iter().all(|child| self.may_match_inner(child)),
            TokenQuery::Or(children) => children.iter().any(|child| self.may_match_inner(child)),
            TokenQuery::Not(child) => !self.must_match_inner(child),
        }
    }

    /// Returns `true` when every row in the chunk satisfies the query.
    #[must_use]
    pub fn must_match(&self, query: &TokenQuery) -> bool {
        if self.rows == 0 {
            return false;
        }
        self.must_match_inner(query)
    }

    fn must_match_inner(&self, query: &TokenQuery) -> bool {
        match query {
            TokenQuery::Token(token) => self.posting(token).len() == self.rows as usize,
            TokenQuery::And(children) => children.iter().all(|child| self.must_match_inner(child)),
            TokenQuery::Or(children) => children.iter().any(|child| self.must_match_inner(child)),
            TokenQuery::Not(child) => !self.may_match_inner(child),
        }
    }

    /// Appends the serialized index to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        write_u64(out, u64::from(self.rows));
        write_u64(out, self.postings.len() as u64);
        for (token, rows) in &self.postings {
            write_u64(out, token.len() as u64);
            out.extend_from_slice(token.as_bytes());
            write_u64(out, rows.len() as u64);
            let mut previous = 0u32;
            for &row in rows {
                write_u64(out, u64::from(row - previous));
                previous = row;
            }
        }
    }

    /// Parses an index produced by [`TokenIndex::encode`].
    pub(crate) fn decode(reader: &mut Reader<'_>) -> Result<Self, TableError> {
        let rows = reader.varint()?;
        let rows =
            u32::try_from(rows).map_err(|_| TableError::corrupt("token row count too large"))?;
        let tokens = reader.varint_usize()?;
        if tokens > crate::MAX_VALUES {
            return Err(TableError::corrupt("token index is too large"));
        }
        let mut postings = BTreeMap::new();
        for _ in 0..tokens {
            let len = reader.varint_usize()?;
            if len == 0 || len > crate::MAX_BYTES {
                return Err(TableError::corrupt("invalid token length"));
            }
            let bytes = reader.bytes(len)?;
            let token = String::from_utf8(bytes.to_vec())
                .map_err(|_| TableError::corrupt("token is not UTF-8"))?;
            let count = reader.varint_usize()?;
            if count > rows as usize {
                return Err(TableError::corrupt("token posting list is too long"));
            }
            let mut list = Vec::with_capacity(count);
            let mut previous = 0u32;
            for _ in 0..count {
                let delta = reader.varint()?;
                let delta = u32::try_from(delta)
                    .map_err(|_| TableError::corrupt("token row delta too large"))?;
                let row = previous
                    .checked_add(delta)
                    .ok_or_else(|| TableError::corrupt("token row overflow"))?;
                if row >= rows {
                    return Err(TableError::corrupt("token row is out of range"));
                }
                list.push(row);
                previous = row;
            }
            if postings.insert(token, list).is_some() {
                return Err(TableError::corrupt("duplicate token in index"));
            }
        }
        Ok(Self { rows, postings })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenization_splits_on_punctuation() {
        assert_eq!(
            tokenize("The quick, brown-fox!"),
            vec!["the", "quick", "brown", "fox"]
        );
        assert_eq!(tokenize("  "), Vec::<String>::new());
        assert_eq!(
            tokenize("Rusty_PostgreSQL 17"),
            vec!["rusty", "postgresql", "17"]
        );
    }

    #[test]
    fn query_boolean_combination() {
        let query = TokenQuery::and([
            TokenQuery::token("quick"),
            TokenQuery::negate(TokenQuery::token("lazy")),
        ]);
        assert!(query.matches("the quick brown fox"));
        assert!(!query.matches("the quick lazy dog"));
        let or = TokenQuery::or([TokenQuery::token("cat"), TokenQuery::token("dog")]);
        assert!(or.matches("a dog"));
        assert!(!or.matches("a cow"));
    }

    #[test]
    fn chunk_level_pruning_is_conservative() {
        let index = TokenIndex::build(
            3,
            vec![
                (0, "quick brown".to_owned()),
                (1, "quick fox".to_owned()),
                (2, "quick dog".to_owned()),
            ],
        );
        assert!(index.may_match(&TokenQuery::token("quick")));
        assert!(index.must_match(&TokenQuery::token("quick")));
        assert!(!index.may_match(&TokenQuery::token("lazy")));
        assert!(index.may_match(&TokenQuery::negate(TokenQuery::token("brown"))));
        assert!(!index.may_match(&TokenQuery::negate(TokenQuery::token("quick"))));
        assert!(index.must_match(&TokenQuery::or([
            TokenQuery::token("quick"),
            TokenQuery::token("missing")
        ])));
    }

    #[test]
    fn serialization_roundtrip() {
        let index = TokenIndex::build(
            5,
            vec![
                (0, "a b".to_owned()),
                (2, "b c".to_owned()),
                (4, "a".to_owned()),
            ],
        );
        let mut bytes = Vec::new();
        index.encode(&mut bytes);
        let mut reader = Reader::new(&bytes);
        let restored = TokenIndex::decode(&mut reader).expect("decode");
        assert_eq!(restored, index);
        assert!(reader.is_empty());
    }

    #[test]
    fn corrupt_index_is_rejected() {
        let index = TokenIndex::build(2, vec![(0, "a".to_owned())]);
        let mut bytes = Vec::new();
        index.encode(&mut bytes);
        bytes.pop();
        let mut reader = Reader::new(&bytes);
        assert!(TokenIndex::decode(&mut reader).is_err());
    }
}
