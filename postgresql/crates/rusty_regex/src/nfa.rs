//! Thompson NFA instruction set.

use crate::ast::{CharClass, case_eq};

pub(crate) use crate::ast::AssertKind;

/// A single-character test attached to a consuming instruction.
#[derive(Debug, Clone)]
pub(crate) enum Matcher {
    /// `.`: any character, optionally excluding newline.
    Any {
        /// Whether newline is matched.
        match_newline: bool,
    },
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
            Self::Any { match_newline } => *match_newline || c != '\n',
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
            } => class.matches_with(c, *case_insensitive),
        }
    }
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
    /// Consume one extended grapheme cluster, then continue.
    Grapheme {
        /// Successor instruction.
        next: usize,
    },
    /// Evaluate a lookahead or lookbehind constraint.
    Look {
        /// Whether the constraint must match (positive) or must not match.
        positive: bool,
        /// Whether the constraint inspects the text before the position.
        behind: bool,
        /// First instruction of the constraint body.
        body: usize,
        /// Marker instruction that ends the constraint body.
        end: usize,
        /// Successor in the enclosing expression.
        next: usize,
        /// Identifier used to memoize results.
        id: u32,
        /// Whether the body contains capture groups.
        captures: bool,
    },
    /// End marker of a lookahead body.
    LookEnd,
    /// Enter an atomic group.
    AtomicEnter {
        /// Atomic group identifier.
        group: u32,
        /// First instruction of the group body.
        next: usize,
    },
    /// Leave an atomic group, committing the preferred result.
    AtomicExit {
        /// Atomic group identifier.
        group: u32,
        /// Successor in the enclosing expression.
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
    /// Mandatory literal prefix, with a case-insensitive flag.
    pub(crate) prefix: Option<(Vec<char>, bool)>,
    /// Character tests that can begin a match, when no empty match is
    /// possible.
    pub(crate) first: Option<Vec<Matcher>>,
    /// Whether any instruction is a backreference.
    pub(crate) has_backref: bool,
}
