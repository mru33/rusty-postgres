//! The compiled regular expression and its matching API.

use std::borrow::Cow;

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

/// Iterator over non-overlapping matches returned by [`Regex::find_iter`]
/// and [`Regex::matches_iter`].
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

/// Iterator over the captures of non-overlapping matches returned by
/// [`Regex::captures_iter`].
pub struct CaptureMatches<'r, 'h> {
    regex: &'r Regex,
    text: &'h str,
    chars: Vec<char>,
    offsets: Vec<usize>,
    pos: usize,
}

impl<'r, 'h> Iterator for CaptureMatches<'r, 'h> {
    type Item = Captures<'r, 'h>;

    fn next(&mut self) -> Option<Captures<'r, 'h>> {
        if self.pos > self.chars.len() {
            return None;
        }
        let caps = self.regex.capture_chars(&self.chars, self.pos)?;
        let end = caps[1];
        self.pos = if end > self.pos { end } else { self.pos + 1 };
        Some(self.regex.captures_from(self.text, caps, &self.offsets))
    }
}

/// Iterator over the fields of a haystack separated by matches, returned by
/// [`Regex::split`] and [`Regex::splitn`].
pub struct Split<'r, 'h> {
    regex: &'r Regex,
    text: &'h str,
    chars: Vec<char>,
    offsets: Vec<usize>,
    last: usize,
    search: usize,
    limit: usize,
    done: bool,
}

impl<'h> Iterator for Split<'_, 'h> {
    type Item = &'h str;

    fn next(&mut self) -> Option<&'h str> {
        if self.done || self.limit == 0 {
            return None;
        }
        if self.limit == 1 {
            self.done = true;
            self.limit = 0;
            return Some(&self.text[self.offsets[self.last]..]);
        }
        match self.regex.find_chars(&self.chars, self.search) {
            Some(caps) => {
                let (start, end) = (caps[0], caps[1]);
                let field = &self.text[self.offsets[self.last]..self.offsets[start]];
                self.last = end;
                self.search = if end > start { end } else { end + 1 };
                self.limit -= 1;
                Some(field)
            }
            None => {
                self.done = true;
                self.limit = 0;
                Some(&self.text[self.offsets[self.last]..])
            }
        }
    }
}

/// A compiled regular expression.
///
/// Matching is performed by simulating a Thompson NFA with a Pike VM, so the
/// running time is bounded by the program size times the haystack length and
/// does not depend on how the pattern could be backtracked.
#[derive(Debug, Clone)]
pub struct Regex {
    source: String,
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
            source: pattern.to_string(),
            program,
            groups: parsed.groups as usize,
            names: parsed.names,
            max_input: None,
        })
    }

    /// The pattern this expression was compiled from.
    pub fn as_str(&self) -> &str {
        &self.source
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
    /// backreferences, lookahead or atomic groups and its state cache does not
    /// fill up; otherwise they fall back to the Pike VM.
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
        Some(self.captures_from(haystack, caps, &offsets))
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

    /// Iterate over non-overlapping matches. Alias of [`Regex::find_iter`].
    pub fn matches_iter<'r>(&'r self, haystack: &str) -> Matches<'r> {
        self.find_iter(haystack)
    }

    /// Iterate over the capture groups of non-overlapping matches.
    ///
    /// After an empty match the search advances by one character.
    pub fn captures_iter<'r, 'h>(&'r self, haystack: &'h str) -> CaptureMatches<'r, 'h> {
        let chars: Vec<char> = haystack.chars().collect();
        let offsets = byte_offsets(&chars);
        let pos = if self.within_limit(haystack) {
            0
        } else {
            chars.len() + 1
        };
        CaptureMatches {
            regex: self,
            text: haystack,
            chars,
            offsets,
            pos,
        }
    }

    /// Replace the first match with an expanded replacement string.
    ///
    /// The replacement may reference groups as `$0`..`$9`, `${name}`,
    /// `\1`..`\9`, and may use `$$` for a literal dollar sign and `\\` for a
    /// literal backslash. An unknown group reference expands to nothing.
    pub fn replace<'h>(&self, text: &'h str, replacement: &str) -> Cow<'h, str> {
        self.replace_impl(text, replacement, false)
    }

    /// Replace every non-overlapping match with an expanded replacement
    /// string.
    ///
    /// See [`Regex::replace`] for the replacement syntax. After an empty match
    /// the search advances by one character.
    pub fn replace_all<'h>(&self, text: &'h str, replacement: &str) -> Cow<'h, str> {
        self.replace_impl(text, replacement, true)
    }

    /// Replace the first match with the result of a closure.
    pub fn replace_with<'h, F>(&self, text: &'h str, replace: F) -> Cow<'h, str>
    where
        F: FnMut(&Captures<'_, '_>) -> String,
    {
        self.replace_with_impl(text, replace, false)
    }

    /// Replace every non-overlapping match with the result of a closure.
    pub fn replace_all_with<'h, F>(&self, text: &'h str, replace: F) -> Cow<'h, str>
    where
        F: FnMut(&Captures<'_, '_>) -> String,
    {
        self.replace_with_impl(text, replace, true)
    }

    /// Split a haystack on matches.
    ///
    /// Empty fields are preserved: a match at the start yields a leading empty
    /// field, and a match at the end yields a trailing one. After an empty
    /// match the search advances by one character.
    pub fn split<'r, 'h>(&'r self, text: &'h str) -> Split<'r, 'h> {
        self.splitn(text, usize::MAX)
    }

    /// Split a haystack on matches, yielding at most `limit` fields. The last
    /// field is the unsplit remainder. A limit of zero yields nothing.
    pub fn splitn<'r, 'h>(&'r self, text: &'h str, limit: usize) -> Split<'r, 'h> {
        let chars: Vec<char> = text.chars().collect();
        let offsets = byte_offsets(&chars);
        let search = if self.within_limit(text) {
            0
        } else {
            chars.len() + 1
        };
        Split {
            regex: self,
            text,
            chars,
            offsets,
            last: 0,
            search,
            limit,
            done: false,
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

    /// The compiled program, for crate-internal multi-pattern matching.
    pub(crate) fn program(&self) -> &Program {
        &self.program
    }

    fn capture_chars(&self, chars: &[char], start: usize) -> Option<Vec<usize>> {
        pike::captures(&self.program, chars, start)
    }

    fn captures_from<'r, 'h>(
        &'r self,
        haystack: &'h str,
        caps: Vec<usize>,
        offsets: &[usize],
    ) -> Captures<'r, 'h> {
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
        Captures {
            regex: self,
            haystack,
            slots,
        }
    }

    fn replace_impl<'h>(&self, text: &'h str, replacement: &str, all: bool) -> Cow<'h, str> {
        if !self.within_limit(text) {
            return Cow::Borrowed(text);
        }
        let chars: Vec<char> = text.chars().collect();
        let offsets = byte_offsets(&chars);
        let mut out = String::new();
        let mut last = 0;
        let mut search = 0;
        let mut found = false;
        while let Some(caps) = self.capture_chars(&chars, search) {
            found = true;
            let (start, end) = (caps[0], caps[1]);
            out.push_str(&text[offsets[last]..offsets[start]]);
            self.append_replacement(&mut out, &caps, &offsets, text, replacement);
            last = end;
            search = if end > start { end } else { end + 1 };
            if !all || search > chars.len() {
                break;
            }
        }
        if !found {
            return Cow::Borrowed(text);
        }
        out.push_str(&text[offsets[last]..]);
        Cow::Owned(out)
    }

    fn replace_with_impl<'h, F>(&self, text: &'h str, mut replace: F, all: bool) -> Cow<'h, str>
    where
        F: FnMut(&Captures<'_, '_>) -> String,
    {
        if !self.within_limit(text) {
            return Cow::Borrowed(text);
        }
        let chars: Vec<char> = text.chars().collect();
        let offsets = byte_offsets(&chars);
        let mut out = String::new();
        let mut last = 0;
        let mut search = 0;
        let mut found = false;
        while let Some(caps) = self.capture_chars(&chars, search) {
            found = true;
            let (start, end) = (caps[0], caps[1]);
            out.push_str(&text[offsets[last]..offsets[start]]);
            let captures = self.captures_from(text, caps, &offsets);
            out.push_str(&replace(&captures));
            last = end;
            search = if end > start { end } else { end + 1 };
            if !all || search > chars.len() {
                break;
            }
        }
        if !found {
            return Cow::Borrowed(text);
        }
        out.push_str(&text[offsets[last]..]);
        Cow::Owned(out)
    }

    /// Text of one group, given character-indexed capture slots.
    fn group_text<'h>(
        &self,
        caps: &[usize],
        offsets: &[usize],
        haystack: &'h str,
        index: usize,
    ) -> Option<&'h str> {
        if index > self.groups {
            return None;
        }
        let (start, end) = (caps[2 * index], caps[2 * index + 1]);
        if start == pike::NONE || end == pike::NONE || start > end {
            return None;
        }
        Some(&haystack[offsets[start]..offsets[end]])
    }

    fn append_group_index(
        &self,
        out: &mut String,
        caps: &[usize],
        offsets: &[usize],
        haystack: &str,
        index: usize,
    ) {
        if let Some(text) = self.group_text(caps, offsets, haystack, index) {
            out.push_str(text);
        }
    }

    fn append_group_ref(
        &self,
        out: &mut String,
        caps: &[usize],
        offsets: &[usize],
        haystack: &str,
        name: &str,
    ) {
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_digit()) {
            let index: usize = name.parse().unwrap_or(usize::MAX);
            self.append_group_index(out, caps, offsets, haystack, index);
        } else if let Some(index) = self.group_index(name) {
            self.append_group_index(out, caps, offsets, haystack, index);
        }
    }

    fn append_replacement(
        &self,
        out: &mut String,
        caps: &[usize],
        offsets: &[usize],
        haystack: &str,
        replacement: &str,
    ) {
        let mut chars = replacement.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '$' => match chars.peek().copied() {
                    Some('$') => {
                        chars.next();
                        out.push('$');
                    }
                    Some('{') => {
                        chars.next();
                        let mut name = String::new();
                        let mut closed = false;
                        for next in chars.by_ref() {
                            if next == '}' {
                                closed = true;
                                break;
                            }
                            name.push(next);
                        }
                        if closed {
                            self.append_group_ref(out, caps, offsets, haystack, &name);
                        } else {
                            out.push_str("${");
                            out.push_str(&name);
                        }
                    }
                    Some(digit) if digit.is_ascii_digit() => {
                        chars.next();
                        let index = digit as usize - '0' as usize;
                        self.append_group_index(out, caps, offsets, haystack, index);
                    }
                    _ => out.push('$'),
                },
                '\\' => match chars.next() {
                    Some('\\') => out.push('\\'),
                    Some(digit) if digit.is_ascii_digit() => {
                        let index = digit as usize - '0' as usize;
                        self.append_group_index(out, caps, offsets, haystack, index);
                    }
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                },
                _ => out.push(c),
            }
        }
    }
}

/// Quote the metacharacters in `text` so it matches literally.
///
/// The result can be embedded in a larger pattern.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '.'
                | '+'
                | '*'
                | '?'
                | '('
                | ')'
                | '|'
                | '['
                | ']'
                | '{'
                | '}'
                | '^'
                | '$'
                | '#'
                | '&'
                | '-'
                | '~'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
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
