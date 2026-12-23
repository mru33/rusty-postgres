//! Lazy DFA used as a fast path for match-only queries.
//!
//! The DFA is built on demand from the NFA. Each state is the set of NFA
//! program counters reachable at one input position, together with the
//! context needed to evaluate zero-width assertions (whether we are at the
//! start, and the word-ness and newline-ness of the previous character).
//! States are cached in a bounded table; when the table is full the query
//! falls back to the Pike VM.

use std::collections::{BTreeSet, HashMap};

use crate::ast::AssertKind;
use crate::nfa::{Inst, Program};

/// Maximum number of DFA states cached for one match-only query.
pub(crate) const MAX_DFA_STATES: usize = 256;

/// Everything that identifies a DFA state.
#[derive(Clone, PartialEq, Eq, Hash)]
struct StateKey {
    pcs: Vec<usize>,
    at_start: bool,
    prev_word: bool,
    prev_newline: bool,
}

struct DfaState {
    key: StateKey,
    transitions: HashMap<char, (usize, bool)>,
    matched: bool,
}

struct LazyDfa<'a> {
    program: &'a Program,
    max_states: usize,
    states: Vec<DfaState>,
    cache: HashMap<StateKey, usize>,
}

pub(crate) fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

pub(crate) fn assertion_holds(
    kind: AssertKind,
    at_start: bool,
    prev_word: bool,
    prev_newline: bool,
    next: Option<char>,
    at_end: bool,
) -> bool {
    let next_word = next.is_some_and(is_word);
    match kind {
        AssertKind::Start => at_start,
        AssertKind::End => at_end,
        AssertKind::LineStart => at_start || prev_newline,
        AssertKind::LineEnd => at_end || next == Some('\n'),
        AssertKind::WordBoundary => prev_word != next_word,
        AssertKind::NotWordBoundary => prev_word == next_word,
        AssertKind::WordStart => !prev_word && next_word,
        AssertKind::WordEnd => prev_word && !next_word,
    }
}

impl<'a> LazyDfa<'a> {
    fn new(program: &'a Program, max_states: usize) -> Self {
        Self {
            program,
            max_states,
            states: Vec::new(),
            cache: HashMap::new(),
        }
    }

    /// Epsilon closure over instructions that do not depend on the next
    /// character. Assertions stay in the set and are resolved later.
    fn closure(&self, seeds: Vec<usize>) -> (Vec<usize>, bool) {
        let mut set = BTreeSet::new();
        let mut stack = seeds;
        let mut matched = false;
        while let Some(pc) = stack.pop() {
            if !set.insert(pc) {
                continue;
            }
            match &self.program.insts[pc] {
                Inst::Jmp { target } => stack.push(*target),
                Inst::Split { first, second } => {
                    stack.push(*second);
                    stack.push(*first);
                }
                Inst::Save { next, .. } => stack.push(*next),
                Inst::Match => matched = true,
                Inst::Char { .. }
                | Inst::Assert { .. }
                | Inst::Backref { .. }
                | Inst::Grapheme { .. }
                | Inst::Look { .. }
                | Inst::LookEnd
                | Inst::AtomicEnter { .. }
                | Inst::AtomicExit { .. } => {}
            }
        }
        (set.into_iter().collect(), matched)
    }

    fn intern(&mut self, key: StateKey, matched: bool) -> Option<usize> {
        if let Some(&id) = self.cache.get(&key) {
            return Some(id);
        }
        if self.states.len() >= self.max_states {
            return None;
        }
        let id = self.states.len();
        self.cache.insert(key.clone(), id);
        self.states.push(DfaState {
            key,
            transitions: HashMap::new(),
            matched,
        });
        Some(id)
    }

    fn start(&mut self) -> Option<usize> {
        let (pcs, matched) = self.closure(vec![self.program.start]);
        self.intern(
            StateKey {
                pcs,
                at_start: true,
                prev_word: false,
                prev_newline: false,
            },
            matched,
        )
    }

    /// Resolve the current instruction set for one step.
    ///
    /// With `next = Some(c)` this consumes `c`: character instructions test
    /// it, assertions are evaluated against it, and the returned seeds are
    /// the successors after consumption. With `next = None` this is the
    /// end-of-input check. The worklist also follows epsilon instructions
    /// that may appear after an assertion.
    fn resolve(
        &self,
        pcs: &[usize],
        at_start: bool,
        prev_word: bool,
        prev_newline: bool,
        next_input: Option<char>,
        at_end: bool,
    ) -> (Vec<usize>, bool) {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<usize> = pcs.to_vec();
        let mut seeds = Vec::new();
        let mut matched = false;
        while let Some(pc) = stack.pop() {
            if !seen.insert(pc) {
                continue;
            }
            match &self.program.insts[pc] {
                Inst::Jmp { target } => stack.push(*target),
                Inst::Split { first, second } => {
                    stack.push(*second);
                    stack.push(*first);
                }
                Inst::Save { next, .. } => stack.push(*next),
                Inst::Assert { kind, next } => {
                    if assertion_holds(*kind, at_start, prev_word, prev_newline, next_input, at_end)
                    {
                        stack.push(*next);
                    }
                }
                Inst::Char { matcher, next } => {
                    if let Some(c) = next_input
                        && matcher.matches(c)
                    {
                        seeds.push(*next);
                    }
                }
                Inst::Match => matched = true,
                Inst::Backref { .. }
                | Inst::Grapheme { .. }
                | Inst::Look { .. }
                | Inst::LookEnd
                | Inst::AtomicEnter { .. }
                | Inst::AtomicExit { .. } => {}
            }
        }
        (seeds, matched)
    }

    /// Compute the state after consuming `c`. The boolean reports a match
    /// that ends before `c` (an assertion such as a word boundary could only
    /// be decided once the next character was known).
    fn transition(&mut self, state: usize, c: char) -> Option<(usize, bool)> {
        if let Some(&next) = self.states[state].transitions.get(&c) {
            return Some(next);
        }
        let at_start = self.states[state].key.at_start;
        let prev_word = self.states[state].key.prev_word;
        let prev_newline = self.states[state].key.prev_newline;
        let (mut seeds, matched_now) = self.resolve(
            &self.states[state].key.pcs,
            at_start,
            prev_word,
            prev_newline,
            Some(c),
            false,
        );
        seeds.push(self.program.start);
        let (pcs, closure_matched) = self.closure(seeds);
        let next = self.intern(
            StateKey {
                pcs,
                at_start: false,
                prev_word: is_word(c),
                prev_newline: c == '\n',
            },
            closure_matched,
        )?;
        self.states[state]
            .transitions
            .insert(c, (next, matched_now));
        Some((next, matched_now))
    }

    fn end_matches(&self, state: usize) -> bool {
        if self.states[state].matched {
            return true;
        }
        let key = &self.states[state].key;
        let mut pcs = key.pcs.clone();
        pcs.push(self.program.start);
        self.resolve(
            &pcs,
            key.at_start,
            key.prev_word,
            key.prev_newline,
            None,
            true,
        )
        .1
    }
}

/// Run the lazy DFA. Returns `None` when the program uses backreferences,
/// lookahead or atomic groups, or when the state cache fills up; the caller
/// must then use the Pike VM.
pub(crate) fn is_match(program: &Program, haystack: &[char], max_states: usize) -> Option<bool> {
    if program.insts.iter().any(|inst| {
        matches!(
            inst,
            Inst::Backref { .. }
                | Inst::Grapheme { .. }
                | Inst::Look { .. }
                | Inst::LookEnd
                | Inst::AtomicEnter { .. }
                | Inst::AtomicExit { .. }
        )
    }) {
        return None;
    }
    let mut dfa = LazyDfa::new(program, max_states);
    let mut state = dfa.start()?;
    if dfa.states[state].matched {
        return Some(true);
    }
    for &c in haystack {
        let (next, matched_now) = dfa.transition(state, c)?;
        if matched_now {
            return Some(true);
        }
        state = next;
        if dfa.states[state].matched {
            return Some(true);
        }
    }
    Some(dfa.end_matches(state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compile;
    use crate::parser;
    use crate::pike;

    fn program(pattern: &str) -> Option<Program> {
        let parsed = parser::parse(pattern, false).ok()?;
        compile::compile(&parsed.ast, parsed.groups).ok()
    }

    fn pike_match(program: &Program, haystack: &str) -> bool {
        let chars: Vec<char> = haystack.chars().collect();
        pike::find(program, &chars, 0).is_some()
    }

    fn dfa_match(program: &Program, haystack: &str, max: usize) -> Option<bool> {
        let chars: Vec<char> = haystack.chars().collect();
        is_match(program, &chars, max)
    }

    fn next_random(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *state
    }

    #[test]
    fn dfa_handles_assertions() {
        for pattern in [
            "^a", "a$", r"\ba\b", r"\ma", r"a\M", r"a\Yb", "(?n)^a$", "(?n)a.b", r"\Baa", "^$",
        ] {
            let program = program(pattern).unwrap_or_else(|| panic!("{pattern} compiles"));
            for haystack in ["", "a", "aa", "a\nb", "ba", "ab", "\na\n", "xaa"] {
                if let Some(result) = dfa_match(&program, haystack, 256) {
                    assert_eq!(
                        result,
                        pike_match(&program, haystack),
                        "pattern {pattern:?} haystack {haystack:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn dfa_and_pike_agree_on_random_corpus() {
        let alphabet: Vec<char> = "ab01._*+?()[]|^$\\-,:<=!dwsDWSbnmMyYnxq é\n"
            .chars()
            .collect();
        let haystacks = [
            "", "a", "ab", "aab", "b\na", "héllo", "0123", "aaaa", "\n\n",
        ];
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..1_000 {
            let len = (next_random(&mut state) % 22) as usize;
            let pattern: String = (0..len)
                .map(|_| alphabet[(next_random(&mut state) as usize) % alphabet.len()])
                .collect();
            let Some(program) = program(&pattern) else {
                continue;
            };
            for haystack in haystacks {
                if let Some(result) = dfa_match(&program, haystack, 64) {
                    assert_eq!(
                        result,
                        pike_match(&program, haystack),
                        "pattern {pattern:?} haystack {haystack:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn dfa_cache_limit_forces_fallback() {
        let program = program("ab").expect("compiles");
        assert_eq!(dfa_match(&program, "ab", 1), None);
        assert_eq!(dfa_match(&program, "ab", 256), Some(true));
    }

    #[test]
    fn dfa_rejects_backreferences() {
        let program = program(r"(a)\1").expect("compiles");
        assert_eq!(dfa_match(&program, "aa", 256), None);
    }
}
