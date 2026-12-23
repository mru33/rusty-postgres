//! Abstract syntax tree produced by the parser.

use crate::unicode::Property;

/// Zero-width assertions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssertKind {
    /// `^` without newline-sensitive matching.
    Start,
    /// `$` without newline-sensitive matching.
    End,
    /// `^` with newline-sensitive matching.
    LineStart,
    /// `$` with newline-sensitive matching.
    LineEnd,
    /// `\b` or `\y`.
    WordBoundary,
    /// `\B` or `\Y`.
    NotWordBoundary,
    /// `\m`: start of a word.
    WordStart,
    /// `\M`: end of a word.
    WordEnd,
}

/// A parsed regular expression.
#[derive(Debug, Clone)]
pub(crate) enum Ast {
    /// Matches the empty string.
    Empty,
    /// A single literal character.
    Literal {
        /// The character to match.
        ch: char,
        /// Whether matching should ignore case.
        case_insensitive: bool,
    },
    /// `.`: any single character, optionally excluding newline.
    Any {
        /// Whether newline is matched.
        match_newline: bool,
    },
    /// A bracket expression.
    Class {
        /// The class to match.
        class: CharClass,
        /// Whether matching should ignore case.
        case_insensitive: bool,
    },
    /// A zero-width assertion.
    Assert(AssertKind),
    /// A capturing group (`index` is `Some`) or a plain group.
    Group {
        /// Capture group number, or `None` for a non-capturing group.
        index: Option<u32>,
        /// Group contents.
        node: Box<Ast>,
    },
    /// A sequence of expressions.
    Concat(Vec<Ast>),
    /// An alternation of expressions.
    Alt(Vec<Ast>),
    /// A repeated expression.
    Repeat {
        /// The repeated expression.
        node: Box<Ast>,
        /// Minimum number of repetitions.
        min: u32,
        /// Maximum number of repetitions, or `None` for unbounded.
        max: Option<u32>,
        /// Whether the greedy alternative is preferred.
        greedy: bool,
    },
    /// A zero-width lookahead or lookbehind constraint.
    Look {
        /// Whether the constraint must match (positive) or must not match.
        positive: bool,
        /// Whether the constraint inspects the text before the position.
        behind: bool,
        /// The constraint expression.
        node: Box<Ast>,
    },
    /// An atomic group: match the inner expression and never backtrack into
    /// it.
    Atomic(Box<Ast>),
    /// `\X`: one extended grapheme cluster.
    Grapheme,
    /// A backreference to a capture group.
    Backref(u32),
}

/// A bracket expression, evaluated as a set expression over code points.
#[derive(Debug, Clone)]
pub(crate) enum CharClass {
    /// An inclusive character range.
    Range(char, char),
    /// A named class, optionally complemented.
    Posix {
        /// The named class.
        class: PosixClass,
        /// Whether the class is complemented.
        negated: bool,
    },
    /// A Unicode property, optionally complemented.
    Property {
        /// The property.
        property: Property,
        /// Whether the property is complemented.
        negated: bool,
    },
    /// The union of several sets.
    Union(Vec<CharClass>),
    /// The intersection of two sets.
    Intersection(Box<CharClass>, Box<CharClass>),
    /// The difference of two sets.
    Difference(Box<CharClass>, Box<CharClass>),
    /// The symmetric difference of two sets.
    SymmetricDifference(Box<CharClass>, Box<CharClass>),
    /// The complement of a set.
    Complement(Box<CharClass>),
}

/// Named character classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PosixClass {
    /// Alphabetic characters.
    Alpha,
    /// Decimal digits.
    Digit,
    /// Alphabetic characters and digits.
    Alnum,
    /// Whitespace.
    Space,
    /// Uppercase characters.
    Upper,
    /// Lowercase characters.
    Lower,
    /// Punctuation.
    Punct,
    /// Visible characters.
    Graph,
    /// Printable characters.
    Print,
    /// Control characters.
    Cntrl,
    /// Hexadecimal digits.
    Xdigit,
    /// Word characters: alphanumerics and underscore.
    Word,
    /// Space and tab.
    Blank,
}

impl PosixClass {
    /// Look up a class by its POSIX name.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "alpha" => Self::Alpha,
            "digit" => Self::Digit,
            "alnum" => Self::Alnum,
            "space" => Self::Space,
            "upper" => Self::Upper,
            "lower" => Self::Lower,
            "punct" => Self::Punct,
            "graph" => Self::Graph,
            "print" => Self::Print,
            "cntrl" => Self::Cntrl,
            "xdigit" => Self::Xdigit,
            "word" => Self::Word,
            "blank" => Self::Blank,
            _ => return None,
        })
    }

    /// Test a character against the class.
    pub(crate) fn matches(self, c: char) -> bool {
        match self {
            Self::Alpha => c.is_alphabetic(),
            Self::Digit => c.is_ascii_digit(),
            Self::Alnum => c.is_alphanumeric(),
            Self::Space => c.is_whitespace(),
            Self::Upper => c.is_uppercase(),
            Self::Lower => c.is_lowercase(),
            Self::Punct => c.is_ascii_punctuation(),
            Self::Graph => !c.is_whitespace() && !c.is_control(),
            Self::Print => !c.is_control(),
            Self::Cntrl => c.is_control(),
            Self::Xdigit => c.is_ascii_hexdigit(),
            Self::Word => c.is_alphanumeric() || c == '_',
            Self::Blank => c == ' ' || c == '\t',
        }
    }
}

impl CharClass {
    /// Test a character against the set, optionally folding case at the
    /// leaves so that complements remain correct.
    pub(crate) fn matches_with(&self, c: char, case_insensitive: bool) -> bool {
        match self {
            Self::Range(start, end) => {
                if case_insensitive {
                    case_variants(c).any(|variant| *start <= variant && variant <= *end)
                } else {
                    *start <= c && c <= *end
                }
            }
            Self::Posix { class, negated } => class.matches(c) != *negated,
            Self::Property { property, negated } => property.matches(c) != *negated,
            Self::Union(items) => items
                .iter()
                .any(|item| item.matches_with(c, case_insensitive)),
            Self::Intersection(left, right) => {
                left.matches_with(c, case_insensitive) && right.matches_with(c, case_insensitive)
            }
            Self::Difference(left, right) => {
                left.matches_with(c, case_insensitive) && !right.matches_with(c, case_insensitive)
            }
            Self::SymmetricDifference(left, right) => {
                left.matches_with(c, case_insensitive) != right.matches_with(c, case_insensitive)
            }
            Self::Complement(inner) => !inner.matches_with(c, case_insensitive),
        }
    }
}

/// The character itself plus its simple case mappings and single-character
/// full fold.
fn case_variants(c: char) -> impl Iterator<Item = char> {
    std::iter::once(c)
        .chain(c.to_lowercase())
        .chain(c.to_uppercase())
        .chain(fold_char(c))
}

/// Full case fold of a character when the fold is a single character.
///
/// Returns `None` for multi-character folds such as `ß` -> `ss`; those are not
/// supported by single-character matching.
pub(crate) fn fold_char(c: char) -> Option<char> {
    match c {
        // Full folds that are not the simple lowercase mapping.
        '\u{017F}' => Some('s'),
        '\u{03C2}' => Some('\u{03C3}'),
        '\u{00B5}' => Some('\u{03BC}'),
        _ => {
            let mut lower = c.to_lowercase();
            let first = lower.next()?;
            if lower.next().is_none() {
                Some(first)
            } else {
                None
            }
        }
    }
}

/// Compare two characters for equality, folding case.
pub(crate) fn case_eq(a: char, b: char) -> bool {
    if a == b {
        return true;
    }
    match (fold_char(a), fold_char(b)) {
        (Some(left), Some(right)) => left == right,
        _ => a.to_lowercase().eq(b.to_lowercase()),
    }
}
