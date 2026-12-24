//! A regular-expression engine for Rusty PostgreSQL.
//!
//! This crate implements the matching engine behind PostgreSQL's `~`, `~*`,
//! `!~`, `!~*`, `SIMILAR TO` and `LIKE` operators. It is written with the
//! Rust standard library only: no third-party crates and no `unsafe` code.
//!
//! Patterns are parsed into a syntax tree, compiled to a Thompson NFA, and
//! executed by a Pike VM. Match-only queries first try a lazily built DFA
//! whose states are cached in a bounded table; queries needing capture
//! groups, or patterns with backreferences, use the Pike VM directly. Both
//! machines simulate the NFA without backtracking, so a match takes time
//! proportional to the program size times the haystack length. There is no
//! catastrophic backtracking on patterns such as `(a+)+$`.
//!
//! # Supported syntax
//!
//! The engine implements an extended regular expression (ARE) subset:
//!
//! - Literals; `.`; anchors `^` and `$`.
//! - Bracket expressions: `[a-z]`, `[^...]`, POSIX classes such as
//!   `[[:alpha:]]`, collating elements `[.a.]`, equivalence classes `[=a=]`,
//!   nested brackets, and the set operators `&&` (intersection), `~~`
//!   (symmetric difference) and `--` (difference), as in `[a-z&&[^aeiou]]`.
//!   The word-boundary classes `[[:<:]]` and `[[:>:]]` are supported as
//!   zero-width assertions.
//! - Unicode properties: `\p{L}`, `\p{Lu}`, `\p{Greek}`, `\p{Script=Han}`,
//!   `\P{...}`, the `key=value` forms `General_Category=...`, `Script=...` and
//!   `Block=...`, and block shorthands such as `\p{InBasicLatin}`.
//! - Escapes: `\d \D \w \W \s \S`, `\\`, `\.`, `\n`, `\t`, `\r`, `\f`, `\v`,
//!   `\a`, `\e`, word boundaries `\b`, `\B`, `\y`, `\Y`, word starts and ends
//!   `\m`, `\M`, backreferences `\1`..`\9`, `\X` for one extended grapheme
//!   cluster, and `\R` for one line break (`\r\n` counts as one).
//! - Alternation `|`, groups `(...)`, non-capturing groups `(?:...)`, named
//!   groups `(?<name>...)` and `(?P<name>...)`, comments `(?#...)`, atomic
//!   groups `(?>...)`, and lookahead `(?=...)`/`(?!...)` and lookbehind
//!   `(?<=...)`/`(?<!...)` constraints.
//! - Quantifiers `* + ? {m} {m,} {m,n}`, greedy, lazy (`*?`, `+?`, `??`,
//!   `{m,n}?`) and possessive (`*+`, `++`, `?+`, `{m,n}+`).
//! - Embedded options `(?i)`, `(?c)`, `(?n)`, `(?m)`, `(?s)`, `(?x)`, `(?q)`
//!   `(?p)` (partial newline-sensitive), `(?w)` (inverse partial) and their
//!   `(?flag:...)` scoped forms, plus [`Regex::new_with_flags`].
//!   `n` and `m` enable newline-sensitive matching (`.` and `[^...]` stop at
//!   newline, and `^`/`$` match at line boundaries); `s` disables it. `x`
//!   ignores whitespace and `#` comments outside bracket expressions, and
//!   `q` quotes everything up to `\E`.
//!
//! # Matching semantics
//!
//! Possessive quantifiers are atomic groups around a greedy quantifier. An
//! atomic group commits to its preferred match: once a path leaves the
//! group, lower-priority alternatives still inside it are discarded. A
//! lookahead runs its body as a nested anchored search at the current
//! position and does not consume input; results are memoized per position
//! when the body has no capture groups. Backreferences schedule a thread at
//! the position where the referenced text ends. Capture selection for them is
//! exact in the common leftmost-first cases; when several paths reach the
//! same backreference at the same position with different captures, the
//! highest-priority path wins, and ambiguous priority orderings may differ
//! from a backtracking engine.
//!
//! Case-insensitive matching uses Unicode case folding: a character is
//! compared using its full fold when the fold is a single character (for
//! example `ſ` folds to `s`, `ς` to `σ`, and `µ` to `μ`). Multi-character
//! folds such as `ß` to `ss` cannot be expressed by single-character matching
//! and are not supported. `\X` consumes a base character together with
//! combining marks, emoji modifiers, ZWJ sequences and regional indicator
//! pairs; `\R` matches CRLF as one unit or any single line-break character.
//!
//! Not implemented: BRE mode, multi-character collating elements,
//! and the partial newline-sensitive modes.
//!
//! # Unicode data
//!
//! General categories, every script in the Unicode data, and every named
//! block are provided by compact range tables generated from Unicode 16.0.0
//! data and checked into the crate. General-category assignments come from
//! the Unicode Character Database, script assignments from `Scripts.txt` and
//! block assignments from `Blocks.txt`. Categories cover every code point
//! (unassigned ones are `Cn`), and all 170 scripts and 338 blocks in the data
//! are included. The tables are sorted by range start and looked up by binary
//! search.
//!
//! # Safety limits
//!
//! The compiled program is capped at 100,000 instructions, repetitions are
//! capped at 10,000, capture groups at 512, nesting at 128 levels, and the
//! lazy DFA caches at most 256 states before falling back to the Pike VM.
//! An optional haystack length limit is available through
//! [`Regex::with_input_limit`]. Every pattern is validated before use, so
//! arbitrary pattern text produces a [`RegexError`] rather than a panic.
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
//! Unicode properties and class set operations work too:
//!
//! ```
//! use rusty_regex::Regex;
//!
//! let greek = Regex::new(r"\p{Greek}+").unwrap();
//! assert!(greek.is_match("αβγ"));
//! let consonants = Regex::new(r"[a-z&&[^aeiou]]+").unwrap();
//! assert_eq!(consonants.find("hello").unwrap().as_str("hello"), "h");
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
mod dfa;
mod error;
mod like;
mod nfa;
mod parser;
mod pike;
mod regex;
mod set;
mod unicode;
mod unicode_data;

pub use error::RegexError;
pub use like::{
    like_match, like_match_with_escape, like_to_regex, like_to_regex_with_escape, similar_match,
    similar_match_with_escape, similar_to_regex, similar_to_regex_with_escape,
};
pub use regex::{CaptureMatches, Captures, Match, Matches, Regex, Split, escape};
pub use set::RegexSet;
