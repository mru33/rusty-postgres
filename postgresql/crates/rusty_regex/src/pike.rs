//! Pike VM: linear-time simulation of the NFA with capture tracking.

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use crate::ast::AssertKind;
use crate::nfa::{Inst, Program};

/// Marker for a capture slot that was never written.
pub(crate) const NONE: usize = usize::MAX;

/// One NFA thread: a program counter, capture slots, a priority rank (smaller
/// is higher priority) and the stack of atomic groups it is inside.
#[derive(Clone)]
struct Thread {
    pc: usize,
    caps: Rc<Vec<usize>>,
    prio: u64,
    atomics: Vec<u32>,
}

/// A deduplicated, priority-ordered set of threads for one input position.
struct ThreadList {
    dense: Vec<Thread>,
    sparse: Vec<usize>,
    committed: Vec<u32>,
}

impl ThreadList {
    fn new(size: usize) -> Self {
        Self {
            dense: Vec::new(),
            sparse: vec![0; size],
            committed: Vec::new(),
        }
    }

    fn contains(&self, pc: usize) -> bool {
        self.sparse[pc] != 0
    }

    fn insert(&mut self, pc: usize, caps: Rc<Vec<usize>>, prio: u64, atomics: Vec<u32>) {
        self.sparse[pc] = self.dense.len() + 1;
        self.dense.push(Thread {
            pc,
            caps,
            prio,
            atomics,
        });
    }

    fn len(&self) -> usize {
        self.dense.len()
    }

    fn is_empty(&self) -> bool {
        self.dense.is_empty()
    }

    fn get(&self, index: usize) -> &Thread {
        &self.dense[index]
    }

    /// Remove the most recently inserted thread.
    fn pop_last(&mut self) {
        if let Some(thread) = self.dense.pop() {
            self.sparse[thread.pc] = 0;
        }
    }

    fn clear(&mut self) {
        for thread in &self.dense {
            self.sparse[thread.pc] = 0;
        }
        self.dense.clear();
        self.committed.clear();
    }
}

/// A resolved view of an instruction, small enough to copy out of the
/// program while other state is mutated.
#[derive(Clone, Copy)]
enum Op {
    Char,
    Split(usize, usize),
    Jmp(usize),
    Save(usize, usize),
    Assert(AssertKind, usize),
    Backref(u32, usize),
    Grapheme(usize),
    Look {
        positive: bool,
        behind: bool,
        body: usize,
        end: usize,
        next: usize,
        id: u32,
        captures: bool,
    },
    AtomicEnter(u32, usize),
    AtomicExit(u32, usize),
    Match,
    Dead,
}

fn op(inst: &Inst) -> Op {
    match inst {
        Inst::Char { .. } => Op::Char,
        Inst::Split { first, second } => Op::Split(*first, *second),
        Inst::Jmp { target } => Op::Jmp(*target),
        Inst::Save { slot, next } => Op::Save(*slot, *next),
        Inst::Assert { kind, next } => Op::Assert(*kind, *next),
        Inst::Backref { group, next } => Op::Backref(*group, *next),
        Inst::Grapheme { next } => Op::Grapheme(*next),
        Inst::Look {
            positive,
            behind,
            body,
            end,
            next,
            id,
            captures,
        } => Op::Look {
            positive: *positive,
            behind: *behind,
            body: *body,
            end: *end,
            next: *next,
            id: *id,
            captures: *captures,
        },
        Inst::LookEnd => Op::Dead,
        Inst::AtomicEnter { group, next } => Op::AtomicEnter(*group, *next),
        Inst::AtomicExit { group, next } => Op::AtomicExit(*group, *next),
        Inst::Match => Op::Match,
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_regional_indicator(c: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&c)
}

fn is_emoji_modifier(c: char) -> bool {
    ('\u{1F3FB}'..='\u{1F3FF}').contains(&c)
}

/// End of the extended grapheme cluster starting at `start`.
///
/// Handles CRLF, combining marks, emoji modifiers, ZWJ sequences and regional
/// indicator pairs.
fn grapheme_end(haystack: &[char], start: usize) -> usize {
    let first = haystack[start];
    let mut end = start + 1;
    if first == '\r' && end < haystack.len() && haystack[end] == '\n' {
        return end + 1;
    }
    if crate::unicode::is_control(first) {
        return end;
    }
    if is_regional_indicator(first) {
        if end < haystack.len() && is_regional_indicator(haystack[end]) {
            end += 1;
        }
        while end < haystack.len()
            && (crate::unicode::is_mark(haystack[end]) || is_emoji_modifier(haystack[end]))
        {
            end += 1;
        }
        return end;
    }
    while end < haystack.len() {
        let c = haystack[end];
        if crate::unicode::is_mark(c) || is_emoji_modifier(c) {
            end += 1;
        } else if c == '\u{200D}' {
            end += 1;
            if end < haystack.len() {
                end += 1;
            }
        } else {
            break;
        }
    }
    end
}

fn assertion_holds(kind: AssertKind, haystack: &[char], pos: usize) -> bool {
    let before_word = pos > 0 && is_word(haystack[pos - 1]);
    let after_word = pos < haystack.len() && is_word(haystack[pos]);
    match kind {
        AssertKind::Start => pos == 0,
        AssertKind::End => pos == haystack.len(),
        AssertKind::LineStart => pos == 0 || haystack[pos - 1] == '\n',
        AssertKind::LineEnd => pos == haystack.len() || haystack[pos] == '\n',
        AssertKind::WordBoundary => before_word != after_word,
        AssertKind::NotWordBoundary => before_word == after_word,
        AssertKind::WordStart => !before_word && after_word,
        AssertKind::WordEnd => before_word && !after_word,
    }
}

/// Find the first occurrence of a literal at or after `start`, comparing
/// characters case-insensitively when requested.
fn find_literal(haystack: &[char], needle: &[char], ci: bool, start: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(start);
    }
    if start + needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0];
    let last_start = haystack.len() - needle.len();
    for pos in start..=last_start {
        let candidate = if ci {
            crate::ast::case_eq(haystack[pos], first)
        } else {
            haystack[pos] == first
        };
        if !candidate {
            continue;
        }
        let matched = needle.iter().skip(1).enumerate().all(|(offset, want)| {
            let got = haystack[pos + offset + 1];
            if ci {
                crate::ast::case_eq(got, *want)
            } else {
                got == *want
            }
        });
        if matched {
            return Some(pos);
        }
    }
    None
}

struct Vm<'a> {
    program: &'a Program,
    haystack: &'a [char],
    pending: BTreeMap<usize, Vec<Thread>>,
    matched: Option<(Rc<Vec<usize>>, u64)>,
    next_prio: u64,
    slots: usize,
    memo: HashMap<(u32, usize), bool>,
    /// Upper bound on the position a nested sub-run may reach. `Some` while
    /// evaluating a lookbehind body, which must end exactly at the current
    /// position.
    sub_stop: Option<usize>,
}

impl<'a> Vm<'a> {
    fn new(program: &'a Program, haystack: &'a [char], requested_slots: usize) -> Self {
        let full = 2 * (program.groups + 1);
        let slots = if program.has_backref {
            full
        } else {
            requested_slots.min(full)
        };
        Self {
            program,
            haystack,
            pending: BTreeMap::new(),
            matched: None,
            next_prio: 0,
            slots,
            memo: HashMap::new(),
            sub_stop: None,
        }
    }

    /// Add a thread and its epsilon closure to `list`, following the
    /// instruction graph in priority order. Returns true when the closure
    /// reaches a match or the `stop` marker, which means every remaining
    /// thread has lower priority.
    fn add_thread(
        &mut self,
        list: &mut ThreadList,
        thread: Thread,
        pos: usize,
        stop: Option<usize>,
    ) -> bool {
        let mut stack: Vec<(usize, Rc<Vec<usize>>, Vec<u32>)> = Vec::new();
        let mut pc = thread.pc;
        let mut caps = thread.caps;
        let mut atomics = thread.atomics;
        let prio = thread.prio;
        loop {
            let committed =
                !atomics.is_empty() && atomics.iter().any(|group| list.committed.contains(group));
            if !committed {
                if Some(pc) == stop {
                    // A lookbehind body only succeeds when it ends exactly at
                    // the position being asserted.
                    if self.sub_stop.is_some_and(|limit| pos != limit) {
                        return false;
                    }
                    if self
                        .matched
                        .as_ref()
                        .is_none_or(|(_, existing)| prio <= *existing)
                    {
                        self.matched = Some((caps, prio));
                    }
                    return true;
                }
                if !list.contains(pc) {
                    list.insert(pc, caps.clone(), prio, atomics.clone());
                    match op(&self.program.insts[pc]) {
                        Op::Jmp(target) => {
                            pc = target;
                            continue;
                        }
                        Op::Split(first, second) => {
                            stack.push((second, caps.clone(), atomics.clone()));
                            pc = first;
                            continue;
                        }
                        Op::Save(slot, next) => {
                            if slot < caps.len() {
                                Rc::make_mut(&mut caps)[slot] = pos;
                            }
                            pc = next;
                            continue;
                        }
                        Op::Assert(kind, next) => {
                            if assertion_holds(kind, self.haystack, pos) {
                                pc = next;
                                continue;
                            }
                        }
                        Op::Backref(group, next) => {
                            let group = group as usize;
                            if 2 * group + 1 < caps.len() {
                                let (start, end) = (caps[2 * group], caps[2 * group + 1]);
                                if start != NONE
                                    && end != NONE
                                    && start <= end
                                    && end <= self.haystack.len()
                                {
                                    let len = end - start;
                                    if pos + len <= self.haystack.len()
                                        && self.haystack[start..end]
                                            == self.haystack[pos..pos + len]
                                    {
                                        if len == 0 {
                                            pc = next;
                                            continue;
                                        }
                                        self.pending.entry(pos + len).or_default().push(Thread {
                                            pc: next,
                                            caps: caps.clone(),
                                            prio,
                                            atomics: atomics.clone(),
                                        });
                                    }
                                }
                            }
                        }
                        Op::Grapheme(next) => {
                            if pos < self.haystack.len() {
                                let end = grapheme_end(self.haystack, pos);
                                self.pending.entry(end).or_default().push(Thread {
                                    pc: next,
                                    caps: caps.clone(),
                                    prio,
                                    atomics: atomics.clone(),
                                });
                            }
                        }
                        Op::Look {
                            positive,
                            behind,
                            body,
                            end,
                            next,
                            id,
                            captures,
                        } => {
                            let result = if behind {
                                self.run_look_behind(id, body, end, pos, &caps, captures)
                            } else {
                                self.run_look(id, body, end, pos, &caps, captures)
                            };
                            match result {
                                Some(after) => {
                                    if positive {
                                        caps = after;
                                        pc = next;
                                        continue;
                                    }
                                }
                                None => {
                                    if !positive {
                                        pc = next;
                                        continue;
                                    }
                                }
                            }
                        }
                        Op::AtomicEnter(group, next) => {
                            atomics.push(group);
                            pc = next;
                            continue;
                        }
                        Op::AtomicExit(group, next) => {
                            // A lower-priority exit is discarded while a
                            // higher-priority thread inside the group can
                            // still make progress; otherwise the group
                            // commits and its alternatives are cut.
                            let blocked = list.dense[..list.dense.len().saturating_sub(1)]
                                .iter()
                                .any(|earlier| {
                                    earlier.atomics.contains(&group)
                                        && self.thread_viable(earlier, pos)
                                });
                            if !blocked {
                                if !list.committed.contains(&group) {
                                    list.committed.push(group);
                                }
                                if let Some(index) = atomics.iter().rposition(|g| *g == group) {
                                    atomics.remove(index);
                                }
                                pc = next;
                                continue;
                            }
                            list.pop_last();
                        }
                        Op::Match => {
                            if self
                                .matched
                                .as_ref()
                                .is_none_or(|(_, existing)| prio <= *existing)
                            {
                                self.matched = Some((caps, prio));
                            }
                            return true;
                        }
                        Op::Char | Op::Dead => {}
                    }
                }
            }
            match stack.pop() {
                Some((next_pc, next_caps, next_atomics)) => {
                    pc = next_pc;
                    caps = next_caps;
                    atomics = next_atomics;
                }
                None => return false,
            }
        }
    }

    /// Whether a thread can still advance at `pos`. Used to decide whether a
    /// lower-priority atomic exit should be held back.
    fn thread_viable(&self, thread: &Thread, pos: usize) -> bool {
        match &self.program.insts[thread.pc] {
            Inst::Char { matcher, .. } => {
                pos < self.haystack.len() && matcher.matches(self.haystack[pos])
            }
            Inst::Assert { kind, .. } => assertion_holds(*kind, self.haystack, pos),
            Inst::Backref { .. } | Inst::Look { .. } => true,
            Inst::Grapheme { .. } => pos < self.haystack.len(),
            // Epsilon instructions have already been expanded into the list;
            // they do not represent a distinct live alternative.
            _ => false,
        }
    }

    /// Evaluate a lookahead body at `pos`, returning the captures after the
    /// preferred match when it succeeds.
    fn run_look(
        &mut self,
        id: u32,
        body: usize,
        end: usize,
        pos: usize,
        caps: &Rc<Vec<usize>>,
        captures: bool,
    ) -> Option<Rc<Vec<usize>>> {
        // A lookahead nested inside a lookbehind may inspect text past the
        // lookbehind's end position.
        let saved_stop = self.sub_stop.take();
        let result = if !captures && !self.program.has_backref {
            if let Some(&hit) = self.memo.get(&(id, pos)) {
                self.sub_stop = saved_stop;
                return hit.then(|| caps.clone());
            }
            let result = self.run_sub(body, end, pos, caps.clone());
            self.memo.insert((id, pos), result.is_some());
            result.map(|_| caps.clone())
        } else {
            self.run_sub(body, end, pos, caps.clone())
        };
        self.sub_stop = saved_stop;
        result
    }

    /// Evaluate a lookbehind body ending at `pos`. Every possible start is
    /// tried from nearest to farthest, with the sub-run bounded so it can only
    /// succeed exactly at `pos`. Results are memoized per position when the
    /// body has no capture groups, which keeps a scan linear in the number of
    /// asserted positions rather than quadratic in the haystack length.
    fn run_look_behind(
        &mut self,
        id: u32,
        body: usize,
        end: usize,
        pos: usize,
        caps: &Rc<Vec<usize>>,
        captures: bool,
    ) -> Option<Rc<Vec<usize>>> {
        let memoizable = !captures && !self.program.has_backref;
        if memoizable {
            if let Some(&hit) = self.memo.get(&(id, pos)) {
                return hit.then(|| caps.clone());
            }
        }
        let saved_stop = self.sub_stop;
        self.sub_stop = Some(pos);
        let mut result = None;
        for start in (0..=pos).rev() {
            if let Some(found) = self.run_sub(body, end, start, caps.clone()) {
                result = Some(found);
                break;
            }
        }
        self.sub_stop = saved_stop;
        if memoizable {
            self.memo.insert((id, pos), result.is_some());
        }
        if captures {
            result
        } else {
            result.map(|_| caps.clone())
        }
    }

    /// Run a nested anchored search and restore the outer machine state.
    fn run_sub(
        &mut self,
        body: usize,
        end: usize,
        pos: usize,
        caps: Rc<Vec<usize>>,
    ) -> Option<Rc<Vec<usize>>> {
        let saved_pending = std::mem::take(&mut self.pending);
        let saved_matched = self.matched.take();
        let saved_stop = self.sub_stop;
        let result = self.run_at(body, Some(end), pos, false, caps);
        self.sub_stop = saved_stop;
        self.pending = saved_pending;
        self.matched = saved_matched;
        result
    }

    /// Run the machine. With `inject` the start thread is added at every
    /// position (unanchored search); otherwise `start_pc` is seeded once at
    /// `start_pos` (anchored sub-run).
    fn run_at(
        &mut self,
        start_pc: usize,
        stop: Option<usize>,
        start_pos: usize,
        inject: bool,
        initial: Rc<Vec<usize>>,
    ) -> Option<Rc<Vec<usize>>> {
        let size = self.program.insts.len();
        let mut clist = ThreadList::new(size);
        let mut nlist = ThreadList::new(size);
        let len = self.haystack.len();
        let mut pos = start_pos;
        let mut seeded = false;
        loop {
            if self.sub_stop.is_some_and(|limit| pos > limit) {
                return self.matched.take().map(|(caps, _)| caps);
            }
            // A commit applies to the threads at one input position; a later
            // iteration may enter the same atomic group again.
            clist.committed.clear();
            if let Some(threads) = self.pending.remove(&pos) {
                for thread in threads {
                    if let Some((_, matched_prio)) = &self.matched
                        && thread.prio > *matched_prio
                    {
                        continue;
                    }
                    if self.add_thread(&mut clist, thread, pos, stop) {
                        break;
                    }
                }
            }
            if inject {
                if self.matched.is_none() {
                    let candidate = pos >= len
                        || self.program.first.as_ref().is_none_or(|set| {
                            set.iter()
                                .any(|matcher| matcher.matches(self.haystack[pos]))
                        });
                    if candidate {
                        let prio = self.next_prio;
                        self.next_prio += 1;
                        let caps = Rc::new(vec![NONE; self.slots]);
                        self.add_thread(
                            &mut clist,
                            Thread {
                                pc: start_pc,
                                caps,
                                prio,
                                atomics: Vec::new(),
                            },
                            pos,
                            stop,
                        );
                    }
                }
            } else if !seeded {
                self.add_thread(
                    &mut clist,
                    Thread {
                        pc: start_pc,
                        caps: initial.clone(),
                        prio: 0,
                        atomics: Vec::new(),
                    },
                    pos,
                    stop,
                );
                seeded = true;
            }
            if clist.is_empty() {
                if let Some((caps, matched_prio)) = self.matched.take() {
                    let next = self
                        .pending
                        .iter()
                        .find(|(pending_pos, threads)| {
                            **pending_pos >= pos
                                && threads.iter().any(|thread| thread.prio <= matched_prio)
                        })
                        .map(|(pending_pos, _)| *pending_pos);
                    if let Some(next) = next {
                        self.matched = Some((caps, matched_prio));
                        pos = next;
                        continue;
                    }
                    return Some(caps);
                }
                if pos >= len {
                    return None;
                }
                pos += 1;
                continue;
            }
            if pos >= len {
                return self.matched.take().map(|(caps, _)| caps);
            }
            let c = self.haystack[pos];
            for index in 0..clist.len() {
                let thread = clist.get(index);
                let action = match &self.program.insts[thread.pc] {
                    Inst::Char { matcher, next } => {
                        if matcher.matches(c) {
                            Some(*next)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(next) = action {
                    let caps = thread.caps.clone();
                    let prio = thread.prio;
                    let atomics = thread.atomics.clone();
                    if self.add_thread(
                        &mut nlist,
                        Thread {
                            pc: next,
                            caps,
                            prio,
                            atomics,
                        },
                        pos + 1,
                        stop,
                    ) {
                        break;
                    }
                }
            }
            clist.clear();
            std::mem::swap(&mut clist, &mut nlist);
            pos += 1;
        }
    }

    /// Top-level unanchored search, with literal-prefix skipping.
    fn find(&mut self, start: usize) -> Option<Rc<Vec<usize>>> {
        if start > self.haystack.len() {
            return None;
        }
        let mut pos = start;
        if let Some((needle, ci)) = &self.program.prefix {
            pos = find_literal(self.haystack, needle, *ci, start)?;
        }
        let caps = Rc::new(vec![NONE; self.slots]);
        self.run_at(self.program.start, None, pos, true, caps)
    }
}

/// Search `haystack` from `start` and return the capture slots of the first
/// match, tracking only the whole-match group.
pub(crate) fn find(program: &Program, haystack: &[char], start: usize) -> Option<Vec<usize>> {
    let mut vm = Vm::new(program, haystack, 2);
    vm.find(start).map(|caps| (*caps).clone())
}

/// Search `haystack` from `start` and return every capture slot of the first
/// match.
pub(crate) fn captures(program: &Program, haystack: &[char], start: usize) -> Option<Vec<usize>> {
    let mut vm = Vm::new(program, haystack, 2 * (program.groups + 1));
    vm.find(start).map(|caps| (*caps).clone())
}
