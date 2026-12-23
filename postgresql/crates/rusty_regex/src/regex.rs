//! The compiled regular expression and its matching API.

use crate::compile;
use crate::dfa;
use crate::error::RegexError;
use crate::nfa::Program;
use crate::parser;
use crate::pike;

/// A byte range of a haystack matched by a [`Regex`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Match {
    /// Byte offset of the first matched character.
    pub start: usize,
    /// Byte offset one past the last matched character.
    pub end: usize,
}

impl Match {
    /// The matched text, given the original haystack.
    pub fn as_str<'h>(&self, haystack: &'h str) -> &'h str {
        &haystack[self.start..self.end]
    }
}

/// Capture groups for one match.
///
/// Group 0 is the whole match; numbered groups start at 1. Groups that did
/// not participate in the match are absent.
#[derive(Debug, Clone)]
pub struct Captures<'r, 'h> {
    regex: &'r Regex,
    haystack: &'h str,
    slots: Vec<Option<(usize, usize)>>,
}

impl<'r, 'h> Captures<'r, 'h> {
    /// Text of the group with the given index.
    pub fn get(&self, index: usize) -> Option<&'h str> {
        self.slots
            .get(index)
            .copied()
            .flatten()
            .map(|(start, end)| &self.haystack[start..end])
    }

    /// Text of the group with the given name.
    pub fn name(&self, name: &str) -> Option<&'h str> {
        let index = self.regex.group_index(name)?;
        self.get(index)
    }

    /// Number of groups, including group 0.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Whether there are no groups at all. Always false, since group 0 is
    /// always present.
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Iterate over the groups, yielding `None` for groups that did not
    /// participate.
    pub fn iter(&self) -> impl Iterator<Item = Option<&'h str>> + '_ {
        (0..self.slots.len()).map(|index| self.get(index))
    }
}

/// Iterator over non-overlapping matches returned by [`Regex::find_iter`].
pub struct Matches<'r> {
    regex: &'r Regex,
    chars: Vec<char>,
    offsets: Vec<usize>,
    pos: usize,
}

impl Iterator for Matches<'_> {
    type Item = Match;

    fn next(&mut self) -> Option<Match> {
        if self.pos > self.chars.len() {
            return None;
        }
        let caps = self.regex.find_chars(&self.chars, self.pos)?;
        let matched = Match {
            start: self.offsets[caps[0]],
            end: self.offsets[caps[1]],
        };
        let end = caps[1];
        self.pos = if end > self.pos { end } else { self.pos + 1 };
        Some(matched)
    }
}

/// A compiled regular expression.
///
/// Matching is performed by simulating a Thompson NFA with a Pike VM, so the
/// running time is bounded by the program size times the haystack length and
/// does not depend on how the pattern could be backtracked.
#[derive(Debug, Clone)]
pub struct Regex {
    program: Program,
    groups: usize,
    names: Vec<(String, u32)>,
    max_input: Option<usize>,
}

impl Regex {
    /// Compile a pattern, case-sensitively.
    ///
    /// # Errors
    ///
    /// Returns [`RegexError`] when the pattern is malformed, uses an
    /// unsupported feature, or exceeds a safety limit.
    pub fn new(pattern: &str) -> Result<Regex, RegexError> {
        Self::new_with_flags(pattern, false)
    }

    /// Compile a pattern, optionally ignoring case.
    ///
    /// # Errors
    ///
    /// Returns [`RegexError`] when the pattern is malformed, uses an
    /// unsupported feature, or exceeds a safety limit.
    pub fn new_with_flags(pattern: &str, case_insensitive: bool) -> Result<Regex, RegexError> {
        let parsed = parser::parse(pattern, case_insensitive)?;
        let program = compile::compile(&parsed.ast, parsed.groups)?;
        Ok(Regex {
            program,
            groups: parsed.groups as usize,
            names: parsed.names,
            max_input: None,
        })
    }

    /// Set a maximum haystack length in bytes.
    ///
    /// Matching methods return no match for longer haystacks. The default is
    /// no limit. This bounds the work a single query can do.
    pub fn with_input_limit(mut self, limit: usize) -> Self {
        self.max_input = Some(limit);
        self
    }

    /// The configured haystack length limit, if any.
    pub fn input_limit(&self) -> Option<usize> {
        self.max_input
    }

    fn within_limit(&self, haystack: &str) -> bool {
        self.max_input.is_none_or(|limit| haystack.len() <= limit)
    }

    /// Whether the pattern matches anywhere in the haystack.
    ///
    /// Match-only queries use the lazy DFA fast path when the pattern has no
    /// backreferences and its state cache does not fill up; otherwise they
    /// fall back to the Pike VM.
    pub fn is_match(&self, haystack: &str) -> bool {
        if !self.within_limit(haystack) {
            return false;
        }
        let chars: Vec<char> = haystack.chars().collect();
        if let Some(result) = dfa::is_match(&self.program, &chars, dfa::MAX_DFA_STATES) {
            return result;
        }
        self.find_chars(&chars, 0).is_some()
    }

    /// The leftmost match in the haystack, if any.
    pub fn find(&self, haystack: &str) -> Option<Match> {
        if !self.within_limit(haystack) {
            return None;
        }
        let chars: Vec<char> = haystack.chars().collect();
        let offsets = byte_offsets(&chars);
        self.find_chars(&chars, 0).map(|caps| Match {
            start: offsets[caps[0]],
            end: offsets[caps[1]],
        })
    }

    /// Capture groups of the leftmost match, if any.
    pub fn captures<'r, 'h>(&'r self, haystack: &'h str) -> Option<Captures<'r, 'h>> {
        if !self.within_limit(haystack) {
            return None;
        }
        let chars: Vec<char> = haystack.chars().collect();
        let offsets = byte_offsets(&chars);
        let caps = self.capture_chars(&chars, 0)?;
        let slots = (0..=self.groups)
            .map(|group| {
                let (start, end) = (caps[2 * group], caps[2 * group + 1]);
                if start == pike::NONE || end == pike::NONE || start > end {
                    None
                } else {
                    Some((offsets[start], offsets[end]))
                }
            })
            .collect();
        Some(Captures {
            regex: self,
            haystack,
            slots,
        })
    }

    /// Iterate over non-overlapping matches.
    pub fn find_iter<'r>(&'r self, haystack: &str) -> Matches<'r> {
        let chars: Vec<char> = haystack.chars().collect();
        let offsets = byte_offsets(&chars);
        let pos = if self.within_limit(haystack) {
            0
        } else {
            chars.len() + 1
        };
        Matches {
            regex: self,
            chars,
            offsets,
            pos,
        }
    }

    /// Index of the capture group with the given name.
    pub fn group_index(&self, name: &str) -> Option<usize> {
        self.names
            .iter()
            .find(|(existing, _)| existing == name)
            .map(|(_, index)| *index as usize)
    }

    /// Iterate over the named capture groups and their indices.
    pub fn group_names(&self) -> impl Iterator<Item = (&str, usize)> + '_ {
        self.names
            .iter()
            .map(|(name, index)| (name.as_str(), *index as usize))
    }

    /// Number of capture groups, including group 0.
    pub fn captures_len(&self) -> usize {
        self.groups + 1
    }

    fn find_chars(&self, chars: &[char], start: usize) -> Option<Vec<usize>> {
        pike::find(&self.program, chars, start)
    }

    fn capture_chars(&self, chars: &[char], start: usize) -> Option<Vec<usize>> {
        pike::captures(&self.program, chars, start)
    }
}

/// Byte offset of every character boundary, plus the final length.
fn byte_offsets(chars: &[char]) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(chars.len() + 1);
    let mut offset = 0;
    for c in chars {
        offsets.push(offset);
        offset += c.len_utf8();
    }
    offsets.push(offset);
    offsets
}
