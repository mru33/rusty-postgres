//! Thompson NFA instruction set.

use crate::ast::{CharClass, case_eq, class_matches_ci};

/// A single-character test attached to a consuming instruction.
#[derive(Debug, Clone)]
pub(crate) enum Matcher {
    /// `.`: matches any character.
    Any,
    /// A literal character.
    Literal {
        /// The character to match.
        ch: char,
        /// Whether to ignore case.
        case_insensitive: bool,
    },
    /// A bracket expression.
    Class {
        /// The class to match.
        class: CharClass,
        /// Whether to ignore case.
        case_insensitive: bool,
    },
}

impl Matcher {
    /// Test one input character.
    pub(crate) fn matches(&self, c: char) -> bool {
        match self {
            Self::Any => true,
            Self::Literal {
                ch,
                case_insensitive,
            } => {
                if *case_insensitive {
                    case_eq(*ch, c)
                } else {
                    *ch == c
                }
            }
            Self::Class {
                class,
                case_insensitive,
            } => {
                if *case_insensitive {
                    class_matches_ci(class, c)
                } else {
                    class.matches(c)
                }
            }
        }
    }
}

/// Zero-width assertions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssertKind {
    /// `^`: at the start of the haystack.
    Start,
    /// `$`: at the end of the haystack.
    End,
    /// `\b`: on a word boundary.
    WordBoundary,
    /// `\B`: not on a word boundary.
    NotWordBoundary,
}

/// One NFA instruction.
#[derive(Debug, Clone)]
pub(crate) enum Inst {
    /// Consume one character matching `matcher`, then continue at `next`.
    Char {
        /// Character test.
        matcher: Matcher,
        /// Successor instruction.
        next: usize,
    },
    /// Continue at `first`, preferring it over `second`.
    Split {
        /// Preferred successor.
        first: usize,
        /// Alternative successor.
        second: usize,
    },
    /// Continue unconditionally at `target`.
    Jmp {
        /// Successor instruction.
        target: usize,
    },
    /// Record the current position in a capture slot, then continue.
    Save {
        /// Capture slot (twice the group number, plus zero for the start).
        slot: usize,
        /// Successor instruction.
        next: usize,
    },
    /// Check a zero-width assertion, then continue.
    Assert {
        /// Assertion to check.
        kind: AssertKind,
        /// Successor instruction.
        next: usize,
    },
    /// Match the text captured by a group, then continue.
    Backref {
        /// Group number.
        group: u32,
        /// Successor instruction.
        next: usize,
    },
    /// The pattern matched.
    Match,
}

/// A compiled program.
#[derive(Debug, Clone)]
pub(crate) struct Program {
    /// All instructions.
    pub(crate) insts: Vec<Inst>,
    /// Entry instruction.
    pub(crate) start: usize,
    /// Number of capture groups, excluding group 0.
    pub(crate) groups: usize,
}
