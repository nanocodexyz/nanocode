use std::ops::Range;

use super::parse::{Node, Parsed};
use super::set::Class;

#[derive(Clone, Copy, Debug)]
pub(super) struct LoopFields {
    pub(super) id: usize,
    pub(super) min: usize,
    pub(super) max: usize,
    pub(super) greedy: bool,
    pub(super) exit: usize,
}

#[derive(Debug)]
pub(super) enum Instruction {
    Char(u32),
    CharSet(Box<[u32]>),
    Bracket(Box<Class>),
    Any {
        dot_all: bool,
    },
    Anchor {
        end: bool,
        multiline: bool,
    },
    WordBoundary {
        invert: bool,
        ignore_case: bool,
    },
    Jump(usize),
    Alt(usize),
    BeginGroup(usize),
    EndGroup(usize),
    ResetGroup(usize),
    BackReference {
        group: usize,
        ignore_case: bool,
    },
    Lookaround {
        negate: bool,
        backwards: bool,
        groups: Range<usize>,
        continuation: usize,
    },
    EnterLoop(LoopFields),
    LoopAgain(usize),
    Goal,
    Fail,
}

#[derive(Debug)]
pub(super) struct Program {
    pub(super) instructions: Vec<Instruction>,
    pub(super) loop_count: usize,
    pub(super) group_count: usize,
    pub(super) anchored: bool,
}

pub(super) fn compile(parsed: Parsed) -> Program {
    let anchored = is_start_anchored(&parsed.node);
    let mut emitter = Emitter {
        instructions: Vec::new(),
        loop_count: 0,
    };
    emitter.emit(&parsed.node);
    emitter.instructions.push(Instruction::Goal);
    Program {
        instructions: emitter.instructions,
        loop_count: emitter.loop_count,
        group_count: usize::from(parsed.group_count),
        anchored,
    }
}

fn is_start_anchored(node: &Node) -> bool {
    match node {
        Node::Anchor {
            end: false,
            multiline: false,
        } => true,
        Node::Cat(nodes) => nodes.first().is_some_and(is_start_anchored),
        Node::Group { contents, .. } => is_start_anchored(contents),
        Node::Alt(nodes) => nodes.iter().all(is_start_anchored),
        _ => false,
    }
}

struct Emitter {
    instructions: Vec<Instruction>,
    loop_count: usize,
}

impl Emitter {
    fn push(&mut self, ins: Instruction) -> usize {
        self.instructions.push(ins);
        self.instructions.len() - 1
    }

    fn emit(&mut self, node: &Node) {
        match node {
            Node::Empty => {}
            Node::Char(c) => {
                self.push(Instruction::Char(*c));
            }
            Node::CharSet(set) if set.is_empty() => {
                self.push(Instruction::Fail);
            }
            Node::CharSet(set) => {
                self.push(Instruction::CharSet(set.clone().into_boxed_slice()));
            }
            Node::Bracket { invert, set } => {
                self.push(Instruction::Bracket(Box::new(Class::new(*invert, set))));
            }
            Node::Any { dot_all } => {
                self.push(Instruction::Any { dot_all: *dot_all });
            }
            Node::Anchor { end, multiline } => {
                self.push(Instruction::Anchor {
                    end: *end,
                    multiline: *multiline,
                });
            }
            Node::WordBoundary {
                invert,
                ignore_case,
            } => {
                self.push(Instruction::WordBoundary {
                    invert: *invert,
                    ignore_case: *ignore_case,
                });
            }
            Node::BackReference { group, ignore_case } => {
                self.push(Instruction::BackReference {
                    group: *group as usize - 1,
                    ignore_case: *ignore_case,
                });
            }
            Node::Cat(nodes) => nodes.iter().for_each(|n| self.emit(n)),
            Node::Alt(nodes) => {
                let mut jumps = Vec::with_capacity(nodes.len().saturating_sub(1));
                for (i, child) in nodes.iter().enumerate() {
                    if i + 1 == nodes.len() {
                        self.emit(child);
                    } else {
                        let alt = self.push(Instruction::Alt(0));
                        self.emit(child);
                        jumps.push(self.push(Instruction::Jump(0)));
                        self.instructions[alt] = Instruction::Alt(self.instructions.len());
                    }
                }
                let end = self.instructions.len();
                for j in jumps {
                    self.instructions[j] = Instruction::Jump(end);
                }
            }
            Node::Group { id, contents } => {
                let id = usize::from(*id);
                self.push(Instruction::BeginGroup(id));
                self.emit(contents);
                self.push(Instruction::EndGroup(id));
            }
            Node::Lookaround {
                negate,
                backwards,
                groups,
                contents,
            } => {
                let idx = self.push(Instruction::Lookaround {
                    negate: *negate,
                    backwards: *backwards,
                    groups: usize::from(groups.start)..usize::from(groups.end),
                    continuation: 0,
                });
                self.emit(contents);
                self.push(Instruction::Goal);
                let cont = self.instructions.len();
                if let Instruction::Lookaround { continuation, .. } = &mut self.instructions[idx] {
                    *continuation = cont;
                }
            }
            Node::Loop {
                body,
                quantifier,
                groups,
            } => {
                let begin = self.push(Instruction::EnterLoop(LoopFields {
                    id: self.loop_count,
                    min: quantifier.min,
                    max: quantifier.max.unwrap_or(usize::MAX),
                    greedy: quantifier.greedy,
                    exit: 0,
                }));
                self.loop_count += 1;
                for g in groups.clone() {
                    self.push(Instruction::ResetGroup(usize::from(g)));
                }
                self.emit(body);
                self.push(Instruction::LoopAgain(begin));
                let exit = self.instructions.len();
                if let Instruction::EnterLoop(fields) = &mut self.instructions[begin] {
                    fields.exit = exit;
                }
            }
        }
    }
}
