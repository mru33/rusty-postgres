//! Thompson NFA construction from the syntax tree.

use crate::ast::Ast;
use crate::error::RegexError;
use crate::nfa::{AssertKind, Inst, Matcher, Program};

/// Upper bound on the number of instructions in a compiled program.
const MAX_PROGRAM_SIZE: usize = 100_000;
/// Maximum recursion depth while compiling.
const MAX_DEPTH: usize = 256;

/// Which patchable field of an instruction a hole refers to.
#[derive(Debug, Clone, Copy)]
enum Slot {
    /// The fallthrough successor.
    Next,
    /// The preferred branch of a split.
    First,
    /// The alternative branch of a split.
    Second,
}

/// A dangling edge waiting to be pointed at another instruction.
#[derive(Debug, Clone, Copy)]
struct Hole {
    inst: usize,
    slot: Slot,
}

/// A compiled fragment with its dangling exit edges.
struct Frag {
    start: usize,
    holes: Vec<Hole>,
}

struct Compiler {
    insts: Vec<Inst>,
}

/// Compile an expression into a program.
pub(crate) fn compile(ast: &Ast, groups: u32) -> Result<Program, RegexError> {
    let mut compiler = Compiler { insts: Vec::new() };
    let open = compiler.emit(Inst::Save {
        slot: 0,
        next: usize::MAX,
    })?;
    let body = compiler.node(ast, 0)?;
    let close = compiler.emit(Inst::Save {
        slot: 1,
        next: usize::MAX,
    })?;
    let matched = compiler.emit(Inst::Match)?;
    compiler.patch(&body.holes, close);
    compiler.patch(
        &[Hole {
            inst: open,
            slot: Slot::Next,
        }],
        body.start,
    );
    compiler.patch(
        &[Hole {
            inst: close,
            slot: Slot::Next,
        }],
        matched,
    );
    Ok(Program {
        insts: compiler.insts,
        start: open,
        groups: groups as usize,
    })
}

impl Compiler {
    fn emit(&mut self, inst: Inst) -> Result<usize, RegexError> {
        if self.insts.len() >= MAX_PROGRAM_SIZE {
            return Err(RegexError::TooLarge);
        }
        let index = self.insts.len();
        self.insts.push(inst);
        Ok(index)
    }

    fn patch(&mut self, holes: &[Hole], target: usize) {
        for hole in holes {
            match (&mut self.insts[hole.inst], hole.slot) {
                (Inst::Char { next, .. }, Slot::Next)
                | (Inst::Save { next, .. }, Slot::Next)
                | (Inst::Assert { next, .. }, Slot::Next)
                | (Inst::Backref { next, .. }, Slot::Next) => *next = target,
                (Inst::Jmp { target: jump }, Slot::Next) => *jump = target,
                (Inst::Split { first, .. }, Slot::First) => *first = target,
                (Inst::Split { second, .. }, Slot::Second) => *second = target,
                _ => {}
            }
        }
    }

    fn empty(&mut self) -> Result<Frag, RegexError> {
        let inst = self.emit(Inst::Jmp { target: usize::MAX })?;
        Ok(Frag {
            start: inst,
            holes: vec![Hole {
                inst,
                slot: Slot::Next,
            }],
        })
    }

    fn concat(&mut self, left: Frag, right: Frag) -> Frag {
        self.patch(&left.holes, right.start);
        Frag {
            start: left.start,
            holes: right.holes,
        }
    }

    fn node(&mut self, ast: &Ast, depth: usize) -> Result<Frag, RegexError> {
        if depth > MAX_DEPTH {
            return Err(RegexError::TooLarge);
        }
        match ast {
            Ast::Empty => self.empty(),
            Ast::Literal {
                ch,
                case_insensitive,
            } => self.consuming(Matcher::Literal {
                ch: *ch,
                case_insensitive: *case_insensitive,
            }),
            Ast::Any => self.consuming(Matcher::Any),
            Ast::Class {
                class,
                case_insensitive,
            } => self.consuming(Matcher::Class {
                class: class.clone(),
                case_insensitive: *case_insensitive,
            }),
            Ast::Start => self.assertion(AssertKind::Start),
            Ast::End => self.assertion(AssertKind::End),
            Ast::WordBoundary(true) => self.assertion(AssertKind::WordBoundary),
            Ast::WordBoundary(false) => self.assertion(AssertKind::NotWordBoundary),
            Ast::Group { index, node } => match index {
                Some(group) => {
                    let open = self.emit(Inst::Save {
                        slot: 2 * (*group as usize),
                        next: usize::MAX,
                    })?;
                    let body = self.node(node, depth + 1)?;
                    let close = self.emit(Inst::Save {
                        slot: 2 * (*group as usize) + 1,
                        next: usize::MAX,
                    })?;
                    self.patch(&body.holes, close);
                    self.patch(
                        &[Hole {
                            inst: open,
                            slot: Slot::Next,
                        }],
                        body.start,
                    );
                    Ok(Frag {
                        start: open,
                        holes: vec![Hole {
                            inst: close,
                            slot: Slot::Next,
                        }],
                    })
                }
                None => self.node(node, depth + 1),
            },
            Ast::Concat(items) => {
                let mut iter = items.iter();
                let Some(first) = iter.next() else {
                    return self.empty();
                };
                let mut frag = self.node(first, depth + 1)?;
                for item in iter {
                    let next = self.node(item, depth + 1)?;
                    frag = self.concat(frag, next);
                }
                Ok(frag)
            }
            Ast::Alt(items) => {
                let mut iter = items.iter();
                let Some(first) = iter.next() else {
                    return self.empty();
                };
                let mut frag = self.node(first, depth + 1)?;
                for item in iter {
                    let right = self.node(item, depth + 1)?;
                    let split = self.emit(Inst::Split {
                        first: frag.start,
                        second: right.start,
                    })?;
                    let mut holes = frag.holes;
                    holes.extend(right.holes);
                    frag = Frag {
                        start: split,
                        holes,
                    };
                }
                Ok(frag)
            }
            Ast::Repeat {
                node,
                min,
                max,
                greedy,
            } => self.repeat(node, *min, *max, *greedy, depth),
            Ast::Backref(group) => {
                let inst = self.emit(Inst::Backref {
                    group: *group,
                    next: usize::MAX,
                })?;
                Ok(Frag {
                    start: inst,
                    holes: vec![Hole {
                        inst,
                        slot: Slot::Next,
                    }],
                })
            }
        }
    }

    fn consuming(&mut self, matcher: Matcher) -> Result<Frag, RegexError> {
        let inst = self.emit(Inst::Char {
            matcher,
            next: usize::MAX,
        })?;
        Ok(Frag {
            start: inst,
            holes: vec![Hole {
                inst,
                slot: Slot::Next,
            }],
        })
    }

    fn assertion(&mut self, kind: AssertKind) -> Result<Frag, RegexError> {
        let inst = self.emit(Inst::Assert {
            kind,
            next: usize::MAX,
        })?;
        Ok(Frag {
            start: inst,
            holes: vec![Hole {
                inst,
                slot: Slot::Next,
            }],
        })
    }

    fn repeat(
        &mut self,
        node: &Ast,
        min: u32,
        max: Option<u32>,
        greedy: bool,
        depth: usize,
    ) -> Result<Frag, RegexError> {
        let mut result: Option<Frag> = None;
        for _ in 0..min {
            let next = self.node(node, depth + 1)?;
            result = Some(match result {
                Some(previous) => self.concat(previous, next),
                None => next,
            });
        }
        match max {
            None => {
                let tail = self.star(node, greedy, depth)?;
                result = Some(match result {
                    Some(previous) => self.concat(previous, tail),
                    None => tail,
                });
            }
            Some(max) => {
                for _ in min..max {
                    let next = self.question(node, greedy, depth)?;
                    result = Some(match result {
                        Some(previous) => self.concat(previous, next),
                        None => next,
                    });
                }
            }
        }
        match result {
            Some(frag) => Ok(frag),
            None => self.empty(),
        }
    }

    fn star(&mut self, node: &Ast, greedy: bool, depth: usize) -> Result<Frag, RegexError> {
        let split = self.emit(Inst::Split {
            first: usize::MAX,
            second: usize::MAX,
        })?;
        let body = self.node(node, depth + 1)?;
        self.patch(&body.holes, split);
        if greedy {
            if let Inst::Split { first, .. } = &mut self.insts[split] {
                *first = body.start;
            }
            Ok(Frag {
                start: split,
                holes: vec![Hole {
                    inst: split,
                    slot: Slot::Second,
                }],
            })
        } else {
            if let Inst::Split { second, .. } = &mut self.insts[split] {
                *second = body.start;
            }
            Ok(Frag {
                start: split,
                holes: vec![Hole {
                    inst: split,
                    slot: Slot::First,
                }],
            })
        }
    }

    fn question(&mut self, node: &Ast, greedy: bool, depth: usize) -> Result<Frag, RegexError> {
        let body = self.node(node, depth + 1)?;
        let split = self.emit(Inst::Split {
            first: usize::MAX,
            second: usize::MAX,
        })?;
        let mut holes = body.holes;
        if greedy {
            if let Inst::Split { first, .. } = &mut self.insts[split] {
                *first = body.start;
            }
            holes.push(Hole {
                inst: split,
                slot: Slot::Second,
            });
        } else {
            if let Inst::Split { second, .. } = &mut self.insts[split] {
                *second = body.start;
            }
            holes.push(Hole {
                inst: split,
                slot: Slot::First,
            });
        }
        Ok(Frag {
            start: split,
            holes,
        })
    }
}
