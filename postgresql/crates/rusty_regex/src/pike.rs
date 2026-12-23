//! Pike VM: linear-time simulation of the NFA with capture tracking.

use std::collections::BTreeMap;

use crate::nfa::{AssertKind, Inst, Program};

/// Marker for a capture slot that was never written.
pub(crate) const NONE: usize = usize::MAX;

/// One NFA thread: a program counter, capture slots and a priority rank
/// (smaller is higher priority).
#[derive(Clone)]
struct Thread {
    pc: usize,
    caps: Vec<usize>,
    prio: u64,
}

/// A deduplicated, priority-ordered set of threads.
struct ThreadList {
    dense: Vec<Thread>,
    sparse: Vec<usize>,
}

impl ThreadList {
    fn new(size: usize) -> Self {
        Self {
            dense: Vec::new(),
            sparse: vec![0; size],
        }
    }

    fn contains(&self, pc: usize) -> bool {
        self.sparse[pc] != 0
    }

    fn insert(&mut self, pc: usize, caps: Vec<usize>, prio: u64) {
        self.sparse[pc] = self.dense.len() + 1;
        self.dense.push(Thread { pc, caps, prio });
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

    fn clear(&mut self) {
        for thread in &self.dense {
            self.sparse[thread.pc] = 0;
        }
        self.dense.clear();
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
    Match,
}

fn op(inst: &Inst) -> Op {
    match inst {
        Inst::Char { .. } => Op::Char,
        Inst::Split { first, second } => Op::Split(*first, *second),
        Inst::Jmp { target } => Op::Jmp(*target),
        Inst::Save { slot, next } => Op::Save(*slot, *next),
        Inst::Assert { kind, next } => Op::Assert(*kind, *next),
        Inst::Backref { group, next } => Op::Backref(*group, *next),
        Inst::Match => Op::Match,
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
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

struct Vm<'a> {
    program: &'a Program,
    haystack: &'a [char],
    pending: BTreeMap<usize, Vec<Thread>>,
    matched: Option<(Vec<usize>, u64)>,
    next_prio: u64,
}

impl<'a> Vm<'a> {
    fn new(program: &'a Program, haystack: &'a [char]) -> Self {
        Self {
            program,
            haystack,
            pending: BTreeMap::new(),
            matched: None,
            next_prio: 0,
        }
    }

    /// Add a thread and its epsilon closure to `list`, following the
    /// instruction graph in priority order. Returns true when the closure
    /// reaches a match, which means every remaining thread has lower
    /// priority.
    fn add_thread(&mut self, list: &mut ThreadList, thread: Thread, pos: usize) -> bool {
        let mut stack: Vec<(usize, Vec<usize>)> = Vec::new();
        let mut pc = thread.pc;
        let mut caps = thread.caps;
        let prio = thread.prio;
        loop {
            if !list.contains(pc) {
                list.insert(pc, caps.clone(), prio);
                match op(&self.program.insts[pc]) {
                    Op::Jmp(target) => {
                        pc = target;
                        continue;
                    }
                    Op::Split(first, second) => {
                        stack.push((second, caps.clone()));
                        pc = first;
                        continue;
                    }
                    Op::Save(slot, next) => {
                        caps[slot] = pos;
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
                        let (start, end) = (caps[2 * group], caps[2 * group + 1]);
                        if start != NONE
                            && end != NONE
                            && start <= end
                            && end <= self.haystack.len()
                        {
                            let len = end - start;
                            if pos + len <= self.haystack.len()
                                && self.haystack[start..end] == self.haystack[pos..pos + len]
                            {
                                if len == 0 {
                                    pc = next;
                                    continue;
                                }
                                self.pending.entry(pos + len).or_default().push(Thread {
                                    pc: next,
                                    caps: caps.clone(),
                                    prio,
                                });
                            }
                        }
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
                    Op::Char => {}
                }
            }
            match stack.pop() {
                Some((next_pc, next_caps)) => {
                    pc = next_pc;
                    caps = next_caps;
                }
                None => return false,
            }
        }
    }

    /// Run the VM from a character offset and return the capture slots of
    /// the leftmost-first match.
    fn find(&mut self, start: usize) -> Option<Vec<usize>> {
        let size = self.program.insts.len();
        let slots = 2 * (self.program.groups + 1);
        let mut clist = ThreadList::new(size);
        let mut nlist = ThreadList::new(size);
        let len = self.haystack.len();
        let mut pos = start;
        loop {
            if let Some(threads) = self.pending.remove(&pos) {
                for thread in threads {
                    if let Some((_, matched_prio)) = &self.matched
                        && thread.prio > *matched_prio
                    {
                        continue;
                    }
                    if self.add_thread(&mut clist, thread, pos) {
                        break;
                    }
                }
            }
            if self.matched.is_none() {
                let caps = vec![NONE; slots];
                let prio = self.next_prio;
                self.next_prio += 1;
                self.add_thread(
                    &mut clist,
                    Thread {
                        pc: self.program.start,
                        caps,
                        prio,
                    },
                    pos,
                );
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
                    if self.add_thread(
                        &mut nlist,
                        Thread {
                            pc: next,
                            caps,
                            prio,
                        },
                        pos + 1,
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
}

/// Search `haystack` from `start` (a character offset) and return the
/// capture slots of the first match, in character positions.
pub(crate) fn find(program: &Program, haystack: &[char], start: usize) -> Option<Vec<usize>> {
    let mut vm = Vm::new(program, haystack);
    vm.find(start)
}
