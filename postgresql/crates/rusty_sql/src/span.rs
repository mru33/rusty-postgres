//! Byte spans shared by the lexer and the raw parse tree.

/// A half-open byte range into the original SQL text.
///
/// Spans are produced by the [`lexer`](crate::lexer) and attached to every
/// token and parse-tree node, so later stages (analysis, error reporting) can
/// point back at the exact source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    /// Byte offset of the first byte covered by the span.
    pub start: usize,
    /// Byte offset one past the last byte covered by the span.
    pub end: usize,
}

impl Span {
    /// Creates a span covering the half-open range `start..end`.
    #[must_use]
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    /// Creates an empty span at `position`.
    #[must_use]
    pub const fn empty(position: usize) -> Self {
        Self {
            start: position,
            end: position,
        }
    }

    /// Returns the number of bytes covered by the span.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// Returns `true` when the span covers no bytes.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.start >= self.end
    }

    /// Returns the smallest span covering both `self` and `other`.
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }

    /// Returns the source text covered by the span.
    ///
    /// Returns `""` when the span does not fall on valid UTF-8 boundaries of
    /// `source`; well-formed spans from the lexer always do.
    #[must_use]
    pub fn text<'a>(&self, source: &'a str) -> &'a str {
        source.get(self.start..self.end).unwrap_or("")
    }
}
