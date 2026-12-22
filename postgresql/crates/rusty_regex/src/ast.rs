//! Abstract syntax tree produced by the parser.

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
    /// `.`: any single character.
    Any,
    /// A bracket expression.
    Class {
        /// The class to match.
        class: CharClass,
        /// Whether matching should ignore case.
        case_insensitive: bool,
    },
    /// `^`: start of the haystack.
    Start,
    /// `$`: end of the haystack.
    End,
    /// `\b` (true) or `\B` (false).
    WordBoundary(bool),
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
    /// A backreference to a capture group.
    Backref(u32),
}

/// A bracket expression such as `[a-z_]` or `[^[:digit:]]`.
#[derive(Debug, Clone)]
pub(crate) struct CharClass {
    /// Whether the whole set is complemented.
    pub(crate) negated: bool,
    /// The members of the set.
    pub(crate) items: Vec<ClassItem>,
}

/// One member of a [`CharClass`].
#[derive(Debug, Clone)]
pub(crate) enum ClassItem {
    /// An inclusive character range.
    Range(char, char),
    /// A named class, optionally complemented.
    Posix {
        /// The named class.
        class: PosixClass,
        /// Whether the class is complemented.
        negated: bool,
    },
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
    /// Test a character against the members, ignoring the outer negation.
    fn matches_positive(&self, c: char) -> bool {
        self.items.iter().any(|item| match item {
            ClassItem::Range(start, end) => *start <= c && c <= *end,
            ClassItem::Posix { class, negated } => class.matches(c) != *negated,
        })
    }

    /// Test a character against the class, honouring the outer negation.
    pub(crate) fn matches(&self, c: char) -> bool {
        self.matches_positive(c) != self.negated
    }
}

/// Compare two characters for equality, folding case.
pub(crate) fn case_eq(a: char, b: char) -> bool {
    a == b || a.to_lowercase().eq(b.to_lowercase())
}

/// Test a character against a class while ignoring case.
pub(crate) fn class_matches_ci(class: &CharClass, c: char) -> bool {
    let mut hit = class.matches_positive(c);
    if !hit {
        hit = c
            .to_lowercase()
            .any(|lower| lower != c && class.matches_positive(lower))
            || c.to_uppercase()
                .any(|upper| upper != c && class.matches_positive(upper));
    }
    hit != class.negated
}
