//! Matching several patterns at once.

use crate::compile;
use crate::dfa::{assertion_holds, is_word};
use crate::error::RegexError;
use crate::nfa::Inst;
use crate::regex::Regex;

/// A set of regular expressions matched together.
///
/// All patterns that can be simulated without captures (no backreferences,
/// lookahead or atomic groups) are relocated into one combined NFA and run
/// with a single set-based simulation, so the haystack is scanned once
/// rather than once per pattern. Patterns that need the capture machinery
/// are evaluated individually as a fallback, and only if the combined scan
/// did not already report them.
#[derive(Debug, Clone)]
pub struct RegexSet {
    insts: Vec<Inst>,
    starts: Vec<usize>,
    match_map: Vec<usize>,
    count: usize,
    fallbacks: Vec<(usize, Regex)>,
}

/// Relocate every instruction target by `base`.
fn relocate(inst: &Inst, base: usize) -> Inst {
    match inst {
        Inst::Char { matcher, next } => Inst::Char {
            matcher: matcher.clone(),
            next: next + base,
        },
        Inst::Split { first, second } => Inst::Split {
            first: first + base,
            second: second + base,
        },
        Inst::Jmp { target } => Inst::Jmp {
            target: target + base,
        },
        Inst::Save { slot, next } => Inst::Save {
            slot: *slot,
            next: next + base,
        },
        Inst::Assert { kind, next } => Inst::Assert {
            kind: *kind,
            next: next + base,
        },
        Inst::Backref { group, next } => Inst::Backref {
            group: *group,
            next: next + base,
        },
        Inst::Grapheme { next } => Inst::Grapheme { next: next + base },
        Inst::Look {
            positive,
            behind,
            body,
            end,
            next,
            id,
            captures,
        } => Inst::Look {
            positive: *positive,
            behind: *behind,
            body: body + base,
            end: end + base,
            next: next + base,
            id: *id,
            captures: *captures,
        },
        Inst::LookEnd => Inst::LookEnd,
        Inst::AtomicEnter { group, next } => Inst::AtomicEnter {
            group: *group,
            next: next + base,
        },
        Inst::AtomicExit { group, next } => Inst::AtomicExit {
            group: *group,
            next: next + base,
        },
        Inst::Match => Inst::Match,
    }
}

/// Whether a program can be simulated as a plain instruction set.
fn is_simple(insts: &[Inst]) -> bool {
    !insts.iter().any(|inst| {
        matches!(
            inst,
            Inst::Backref { .. }
                | Inst::Grapheme { .. }
                | Inst::Look { .. }
                | Inst::LookEnd
                | Inst::AtomicEnter { .. }
                | Inst::AtomicExit { .. }
        )
    })
}

impl RegexSet {
    /// Compile a set of patterns.
    ///
    /// # Errors
    ///
    /// Returns [`RegexError`] when any pattern is invalid or the combined
    /// program exceeds the instruction cap.
    pub fn new<I, S>(patterns: I) -> Result<RegexSet, RegexError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut insts = Vec::new();
        let mut starts = Vec::new();
        let mut match_pcs = Vec::new();
        let mut fallbacks = Vec::new();
        let mut count = 0;
        for pattern in patterns {
            let regex = Regex::new(pattern.as_ref())?;
            let program = regex.program();
            if is_simple(&program.insts) {
                let base = insts.len();
                if base + program.insts.len() > compile::MAX_PROGRAM_SIZE {
                    return Err(RegexError::TooLarge);
                }
                let match_pc = program
                    .insts
                    .iter()
                    .position(|inst| matches!(inst, Inst::Match))
                    .ok_or(RegexError::TooLarge)?;
                for inst in &program.insts {
                    insts.push(relocate(inst, base));
                }
                starts.push(base + program.start);
                match_pcs.push(base + match_pc);
            } else {
                starts.push(usize::MAX);
                match_pcs.push(usize::MAX);
                fallbacks.push((count, regex));
            }
            count += 1;
        }
        let mut match_map = vec![usize::MAX; insts.len()];
        for (id, pc) in match_pcs.into_iter().enumerate() {
            if pc != usize::MAX {
                match_map[pc] = id;
            }
        }
        Ok(RegexSet {
            insts,
            starts,
            match_map,
            count,
            fallbacks,
        })
    }

    /// Number of patterns in the set.
    pub fn len(&self) -> usize {
        self.count
    }

    /// Whether the set has no patterns.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Whether any pattern matches the text.
    pub fn is_match(&self, text: &str) -> bool {
        !self.scan(text, true).is_empty()
    }

    /// Indices of every pattern that matches the text, in ascending order.
    pub fn matches(&self, text: &str) -> Vec<usize> {
        self.scan(text, false)
    }

    fn scan(&self, text: &str, stop_early: bool) -> Vec<usize> {
        let mut found = vec![false; self.count];
        let chars: Vec<char> = text.chars().collect();
        let mut seen = vec![0u32; self.insts.len()];
        let mut generation = 1u32;

        let initial: Vec<usize> = self
            .starts
            .iter()
            .copied()
            .filter(|&pc| pc != usize::MAX)
            .collect();
        let (mut current, _) = self.closure(initial, &mut seen, generation, &mut found);
        let mut at_start = true;
        let mut prev_word = false;
        let mut prev_newline = false;
        if stop_early && found.iter().any(|&hit| hit) {
            return self.collect(&found);
        }

        for &c in &chars {
            generation = self.bump(&mut seen, generation);
            let seeds = self.step(
                &current,
                at_start,
                prev_word,
                prev_newline,
                Some(c),
                false,
                &mut seen,
                generation,
                &mut found,
            );
            generation = self.bump(&mut seen, generation);
            let mut stack = seeds;
            stack.extend(self.starts.iter().copied().filter(|&pc| pc != usize::MAX));
            let (next, _) = self.closure(stack, &mut seen, generation, &mut found);
            current = next;
            at_start = false;
            prev_word = is_word(c);
            prev_newline = c == '\n';
            if stop_early && found.iter().any(|&hit| hit) {
                return self.collect(&found);
            }
        }

        generation = self.bump(&mut seen, generation);
        self.step(
            &current,
            at_start,
            prev_word,
            prev_newline,
            None,
            true,
            &mut seen,
            generation,
            &mut found,
        );
        for (id, regex) in &self.fallbacks {
            if !found[*id] && regex.is_match(text) {
                found[*id] = true;
            }
        }
        self.collect(&found)
    }

    fn bump(&self, seen: &mut [u32], generation: u32) -> u32 {
        let next = generation.wrapping_add(1);
        if next == 0 {
            seen.fill(0);
            return 1;
        }
        next
    }

    fn collect(&self, found: &[bool]) -> Vec<usize> {
        found
            .iter()
            .enumerate()
            .filter(|(_, hit)| **hit)
            .map(|(index, _)| index)
            .collect()
    }

    fn closure(
        &self,
        seeds: Vec<usize>,
        seen: &mut [u32],
        generation: u32,
        found: &mut [bool],
    ) -> (Vec<usize>, bool) {
        let mut stack = seeds;
        let mut set = Vec::new();
        let mut matched = false;
        while let Some(pc) = stack.pop() {
            if seen[pc] == generation {
                continue;
            }
            seen[pc] = generation;
            match &self.insts[pc] {
                Inst::Jmp { target } => stack.push(*target),
                Inst::Split { first, second } => {
                    stack.push(*second);
                    stack.push(*first);
                }
                Inst::Save { next, .. } => stack.push(*next),
                Inst::Match => {
                    let id = self.match_map[pc];
                    if id != usize::MAX {
                        found[id] = true;
                        matched = true;
                    }
                }
                Inst::Char { .. } | Inst::Assert { .. } => set.push(pc),
                _ => {}
            }
        }
        (set, matched)
    }

    #[allow(clippy::too_many_arguments)]
    fn step(
        &self,
        pcs: &[usize],
        at_start: bool,
        prev_word: bool,
        prev_newline: bool,
        next_input: Option<char>,
        at_end: bool,
        seen: &mut [u32],
        generation: u32,
        found: &mut [bool],
    ) -> Vec<usize> {
        let mut stack: Vec<usize> = pcs.to_vec();
        let mut seeds = Vec::new();
        while let Some(pc) = stack.pop() {
            if seen[pc] == generation {
                continue;
            }
            seen[pc] = generation;
            match &self.insts[pc] {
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
                Inst::Match => {
                    let id = self.match_map[pc];
                    if id != usize::MAX {
                        found[id] = true;
                    }
                }
                _ => {}
            }
        }
        seeds
    }
}
