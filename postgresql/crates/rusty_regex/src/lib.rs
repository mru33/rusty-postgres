//! A regular-expression engine for Rusty PostgreSQL.
//!
//! This crate implements the matching engine behind PostgreSQL's `~`, `~*`,
//! `!~`, `!~*`, `SIMILAR TO` and `LIKE` operators. It is written with the
//! Rust standard library only: no third-party crates and no `unsafe` code.
//!
//! Patterns are parsed into a syntax tree, compiled to a Thompson NFA, and
//! executed by a Pike VM. The Pike VM keeps a priority-ordered set of threads
//! and advances all of them together, one input character at a time, so a
//! match takes time proportional to the program size times the haystack
//! length. There is no backtracking and therefore no catastrophic
//! backtracking on patterns such as `(a+)+$`. Every query, including
//! match-only queries, runs on the Pike VM; there is no separate DFA fast
//! path.
//!
//! # Supported syntax
//!
//! - Literals; `.` (any character, including newline); anchors `^` and `$`.
//! - Bracket expressions: `[a-z]`, `[^...]`, POSIX classes such as
//!   `[[:alpha:]]`, and escapes inside classes.
//! - Escapes: `\d \D \w \W \s \S`, `\\`, `\.`, `\n`, `\t`, `\r`, `\f`, `\v`,
//!   `\a`, `\e`, word boundaries `\b` and `\B`, and backreferences `\1`..`\9`.
//! - Alternation `|`, groups `(...)`, non-capturing groups `(?:...)`, named
//!   groups `(?<name>...)` and `(?P<name>...)`, comments `(?#...)`.
//! - Quantifiers `* + ? {m} {m,} {m,n}`, greedy and lazy (`*?`, `+?`, `??`,
//!   `{m,n}?`).
//! - Inline case flags `(?i)`, `(?-i)`, `(?i:...)` and `(?-i:...)`, as well as
//!   [`Regex::new_with_flags`].
//!
//! # Safety limits
//!
//! The compiled program is capped at 100,000 instructions, repetitions are
//! capped at 10,000, capture groups at 512, and nesting at 128 levels. Every
//! pattern is validated before use, so arbitrary pattern text produces a
//! [`RegexError`] rather than a panic.
//!
//! # Example
//!
//! ```
//! use rusty_regex::Regex;
//!
//! let re = Regex::new(r"^(\w+)-(\d+)$").unwrap();
//! let caps = re.captures("item-42").unwrap();
//! assert_eq!(caps.get(0), Some("item-42"));
//! assert_eq!(caps.get(1), Some("item"));
//! assert_eq!(caps.get(2), Some("42"));
//! assert!(re.is_match("item-42"));
//! assert!(!re.is_match("item-"));
//! ```
//!
//! SQL pattern helpers are available too:
//!
//! ```
//! use rusty_regex::{like_match, similar_match};
//!
//! assert!(like_match("foo%", "foobar"));
//! assert!(like_match("a_c", "abc"));
//! assert!(similar_match("(ab|cd)+", "abcd"));
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod ast;
mod compile;
mod error;
mod like;
mod nfa;
mod parser;
mod pike;
mod regex;

pub use error::RegexError;
pub use like::{
    like_match, like_match_with_escape, like_to_regex, like_to_regex_with_escape, similar_match,
    similar_match_with_escape, similar_to_regex, similar_to_regex_with_escape,
};
pub use regex::{Captures, Match, Matches, Regex};
