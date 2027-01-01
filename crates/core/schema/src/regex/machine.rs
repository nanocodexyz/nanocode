use std::ops::Range;

use super::program::{Instruction, LoopFields, Program};
use super::unicode;

#[derive(Clone, Copy, Debug, Default)]
struct LoopState {
    iterations: usize,
    entry: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct GroupState {
    start: Option<usize>,
    end: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
enum Backtrack {
    SetPosition {
        ip: usize,
        pos: usize,
    },
    SetLoop {
        id: usize,
        state: LoopState,
    },
    SetGroup {
        id: usize,
        state: GroupState,
    },
    EnterLazyLoop {
        ip: usize,
        entry_before: usize,
        state: LoopState,
    },
}

pub(super) fn is_match(program: &Program, text: &str) -> bool {
    let mut machine = Machine {
        program,
        text,
        loops: vec![LoopState::default(); program.loop_count],
        groups: vec![GroupState::default(); program.group_count],
        stack: Vec::new(),
        saved_groups: Vec::new(),
    };
    let mut start = 0;
    loop {
        if machine.attempt(0, start, true).is_some() {
            return true;
        }
        if program.anchored {
            return false;
        }
        let Some((_, next)) = machine.read(start, true) else {
            return false;
        };
        start = next;
    }
}

struct Machine<'a> {
    program: &'a Program,
    text: &'a str,
    loops: Vec<LoopState>,
    groups: Vec<GroupState>,
    stack: Vec<Backtrack>,
    saved_groups: Vec<GroupState>,
}

impl Machine<'_> {
    #[inline(always)]
    fn read(&self, pos: usize, forward: bool) -> Option<(u32, usize)> {
        let bytes = self.text.as_bytes();
        if forward {
            let &b = bytes.get(pos)?;
            if b.is_ascii() {
                return Some((u32::from(b), pos + 1));
            }
            let c = self.text[pos..].chars().next()?;
            Some((u32::from(c), pos + c.len_utf8()))
        } else {
            let &b = bytes.get(pos.checked_sub(1)?)?;
            if b.is_ascii() {
                return Some((u32::from(b), pos - 1));
            }
            let c = self.text[..pos].chars().next_back()?;
            Some((u32::from(c), pos - c.len_utf8()))
        }
    }

    fn peek(&self, pos: usize, forward: bool) -> Option<u32> {
        self.read(pos, forward).map(|(c, _)| c)
    }

    fn attempt(&mut self, mut ip: usize, mut pos: usize, forward: bool) -> Option<usize> {
        let base = self.stack.len();
        loop {
            match &self.program.instructions[ip] {
                Instruction::Goal => {
                    self.stack.truncate(base);
                    return Some(pos);
                }
                ins => match self.step(ins, ip, &mut pos, forward) {
                    Some(next) => ip = next,
                    None => {
                        if !self.backtrack(base, &mut ip, &mut pos) {
                            return None;
                        }
                    }
                },
            }
        }
    }

    fn step(
        &mut self,
        ins: &Instruction,
        ip: usize,
        pos: &mut usize,
        forward: bool,
    ) -> Option<usize> {
        match ins {
            Instruction::Char(_)
            | Instruction::CharSet(_)
            | Instruction::Bracket(_)
            | Instruction::Any { .. } => {
                let (c, next) = self.read(*pos, forward)?;
                let ok = match ins {
                    Instruction::Char(e) => c == *e,
                    Instruction::CharSet(s) => s.contains(&c),
                    Instruction::Bracket(cl) => cl.contains(c),
                    Instruction::Any { dot_all } => *dot_all || !unicode::is_line_terminator(c),
                    _ => unreachable!(),
                };
                if ok {
                    *pos = next;
                    Some(ip + 1)
                } else {
                    None
                }
            }
            Instruction::Jump(target) => Some(*target),
            Instruction::Alt(secondary) => {
                self.stack.push(Backtrack::SetPosition {
                    ip: *secondary,
                    pos: *pos,
                });
                Some(ip + 1)
            }
            Instruction::Fail => None,
            Instruction::EnterLoop(fields) => {
                self.loops[fields.id].iterations = 0;
                self.run_loop(*fields, *pos, ip)
            }
            Instruction::LoopAgain(begin) => {
                let Instruction::EnterLoop(fields) = self.program.instructions[*begin] else {
                    unreachable!();
                };
                self.run_loop(fields, *pos, *begin)
            }
            Instruction::Lookaround {
                negate,
                backwards,
                groups,
                continuation,
            } => self
                .run_lookaround(ip + 1, *pos, groups.clone(), *negate, !*backwards)
                .then_some(*continuation),
            Instruction::Anchor { end, multiline } => match self.peek(*pos, *end) {
                None => Some(ip + 1),
                Some(c) if *multiline && unicode::is_line_terminator(c) => Some(ip + 1),
                _ => None,
            },
            Instruction::WordBoundary {
                invert,
                ignore_case,
            } => {
                let word = if *ignore_case {
                    unicode::is_word_character_ignoring_case
                } else {
                    unicode::is_word_character
                };
                let ok = (self.peek(*pos, false).is_some_and(word)
                    != self.peek(*pos, true).is_some_and(word))
                    != *invert;
                ok.then_some(ip + 1)
            }
            Instruction::BeginGroup(id) => {
                let state = self.groups[*id];
                self.stack.push(Backtrack::SetGroup { id: *id, state });
                let g = &mut self.groups[*id];
                if forward {
                    g.start = Some(*pos);
                } else {
                    g.end = Some(*pos);
                }
                Some(ip + 1)
            }
            Instruction::EndGroup(id) => {
                let g = &mut self.groups[*id];
                if forward {
                    g.end = Some(*pos);
                } else {
                    g.start = Some(*pos);
                }
                Some(ip + 1)
            }
            Instruction::ResetGroup(id) => {
                let state = self.groups[*id];
                self.stack.push(Backtrack::SetGroup { id: *id, state });
                self.groups[*id] = GroupState::default();
                Some(ip + 1)
            }
            Instruction::BackReference { group, ignore_case } => {
                let g = self.groups[*group];
                let ok = match g.start.zip(g.end) {
                    Some((s, e)) => self.back_reference(s..e, pos, forward, *ignore_case),
                    None => true,
                };
                ok.then_some(ip + 1)
            }
            Instruction::Goal => unreachable!(),
        }
    }

    fn back_reference(
        &self,
        range: Range<usize>,
        pos: &mut usize,
        forward: bool,
        ignore_case: bool,
    ) -> bool {
        if !ignore_case {
            let bytes = self.text.as_bytes();
            let len = range.end - range.start;
            let cmp = if forward {
                if bytes.len() - *pos < len {
                    return false;
                }
                *pos..*pos + len
            } else {
                if *pos < len {
                    return false;
                }
                *pos - len..*pos
            };
            if bytes[cmp.clone()] != bytes[range] {
                return false;
            }
            *pos = if forward { cmp.end } else { cmp.start };
            return true;
        }
        let mut cur = *pos;
        let check = |expected: char, cur: &mut usize| -> bool {
            let Some((c, next)) = self.read(*cur, forward) else {
                return false;
            };
            let exp = u32::from(expected);
            if c != exp && unicode::fold(c) != unicode::fold(exp) {
                return false;
            }
            *cur = next;
            true
        };
        let reference = &self.text[range];
        let matched = if forward {
            reference.chars().all(|e| check(e, &mut cur))
        } else {
            reference.chars().rev().all(|e| check(e, &mut cur))
        };
        if matched {
            *pos = cur;
        }
        matched
    }

    fn run_lookaround(
        &mut self,
        ip: usize,
        pos: usize,
        groups: Range<usize>,
        negate: bool,
        forward: bool,
    ) -> bool {
        let saved = self.saved_groups.len();
        self.saved_groups
            .extend_from_slice(&self.groups[groups.clone()]);
        let matched = self.attempt(ip, pos, forward).is_some();
        if matched && !negate {
            for (offset, &state) in self.saved_groups[saved..].iter().enumerate() {
                self.stack.push(Backtrack::SetGroup {
                    id: groups.start + offset,
                    state,
                });
            }
        } else {
            self.groups[groups].copy_from_slice(&self.saved_groups[saved..]);
        }
        self.saved_groups.truncate(saved);
        matched != negate
    }

    fn enter_iteration(stack: &mut Vec<Backtrack>, pos: usize, id: usize, state: &mut LoopState) {
        stack.push(Backtrack::SetLoop { id, state: *state });
        state.iterations += 1;
        state.entry = pos;
    }

    fn run_loop(&mut self, fields: LoopFields, pos: usize, ip: usize) -> Option<usize> {
        let state = &mut self.loops[fields.id];
        let iter = state.iterations;
        if state.entry == pos && iter > fields.min {
            return None;
        }
        match (iter < fields.max, iter >= fields.min) {
            (false, false) => None,
            (false, true) => Some(fields.exit),
            (true, false) => {
                Self::enter_iteration(&mut self.stack, pos, fields.id, state);
                Some(ip + 1)
            }
            (true, true) if !fields.greedy => {
                let entry_before = state.entry;
                state.entry = pos;
                self.stack.push(Backtrack::EnterLazyLoop {
                    ip,
                    entry_before,
                    state: *state,
                });
                Some(fields.exit)
            }
            (true, true) => {
                self.stack.push(Backtrack::SetPosition {
                    ip: fields.exit,
                    pos,
                });
                Self::enter_iteration(&mut self.stack, pos, fields.id, state);
                Some(ip + 1)
            }
        }
    }

    fn backtrack(&mut self, base: usize, ip: &mut usize, pos: &mut usize) -> bool {
        while self.stack.len() > base {
            match self.stack.pop().unwrap() {
                Backtrack::SetPosition { ip: sip, pos: spos } => {
                    *ip = sip;
                    *pos = spos;
                    return true;
                }
                Backtrack::SetLoop { id, state } => self.loops[id] = state,
                Backtrack::SetGroup { id, state } => self.groups[id] = state,
                Backtrack::EnterLazyLoop {
                    ip: loop_ip,
                    entry_before,
                    state,
                } => {
                    let Instruction::EnterLoop(fields) = self.program.instructions[loop_ip] else {
                        unreachable!();
                    };
                    *ip = loop_ip + 1;
                    *pos = state.entry;
                    self.stack.push(Backtrack::SetLoop {
                        id: fields.id,
                        state: LoopState {
                            entry: entry_before,
                            ..state
                        },
                    });
                    self.loops[fields.id] = state;
                    Self::enter_iteration(
                        &mut self.stack,
                        *pos,
                        fields.id,
                        &mut self.loops[fields.id],
                    );
                    return true;
                }
            }
        }
        false
    }
}
