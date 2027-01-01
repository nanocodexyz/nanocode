use super::{Anchor, Class, CodePointSet, Error, Node, Region, Repeat, SearchError, unicode};
use std::sync::OnceLock;

const RETRY_LIMIT_IN_MATCH: u64 = 10_000_000;
const LATIN1_NUMBER_WORDS: [u32; 6] = [0xB2, 0xB3, 0xB9, 0xBC, 0xBD, 0xBE];
const UNSET: usize = usize::MAX;
const INFINITE: u32 = u32::MAX;
const LEAD_BYTES: [u64; 4] = [u64::MAX, u64::MAX, 0, 0x001F_FFFF_FFFF_FFFC];

#[derive(Clone, Copy, Debug)]
enum Op {
    Lit(u32, u32),
    Set(u32),
    Word(bool),
    Any(bool),
    Push(u32),
    Jump(u32),
    Capture(u32, bool),
    Backref(u32),
    EmptyStart(u32),
    EmptyEnd(u32),
    Mark(u32),
    Cut(u32, bool),
    PopTo(u32),
    Pop,
    Fail,
    StepBack(u32),
    Repeat(u32, bool, u32),
    RepeatInc(u32, bool),
    Assert(Anchor),
    Match,
}

struct CompiledSet([u64; 2], Box<[(u32, u32)]>);

impl CompiledSet {
    fn new(set: &CodePointSet) -> Self {
        let (mut ascii, mut ranges) = ([0_u64; 2], Vec::new());
        for &(lo, hi) in set.ranges() {
            for c in lo..=hi.min(0x7F) {
                ascii[(c / 64) as usize] |= 1 << (c % 64);
            }
            if hi >= 0x80 {
                ranges.push((lo.max(0x80), hi));
            }
        }
        Self(ascii, ranges.into_boxed_slice())
    }

    #[inline]
    fn contains(&self, c: u32) -> bool {
        if c < 0x80 {
            return self.0[(c / 64) as usize] & (1 << (c % 64)) != 0;
        }
        let i = self.1.partition_point(|&(_, hi)| hi < c);
        i < self.1.len() && self.1[i].0 <= c
    }
}

struct RepeatRange(u32, Option<u32>, u32);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct ByteMask([u64; 4]);

impl ByteMask {
    #[inline]
    fn contains(&self, b: u8) -> bool {
        self.0[(b >> 6) as usize] & (1 << (b & 63)) != 0
    }
    fn add(&mut self, b: u8) {
        self.0[(b >> 6) as usize] |= 1 << (b & 63);
    }
    fn or(&mut self, o: Self) {
        for (t, s) in self.0.iter_mut().zip(o.0) {
            *t |= s;
        }
    }
    fn count(&self) -> u32 {
        self.0.iter().map(|w| w.count_ones()).sum()
    }
}

pub(super) struct Program {
    ops: Vec<Op>,
    sets: Vec<CompiledSet>,
    literals: Vec<u8>,
    repeats: Vec<RepeatRange>,
    groups: usize,
    first_bytes: Option<ByteMask>,
    required: Vec<ByteMask>,
}

pub(super) fn compile(mut root: Node, groups: usize) -> Result<Program, Error> {
    resolve_lookbehinds(&mut root)?;
    let mut c = Compiler {
        program: Program {
            ops: Vec::new(),
            sets: Vec::new(),
            literals: Vec::new(),
            repeats: Vec::new(),
            groups,
            first_bytes: None,
            required: Vec::new(),
        },
        marks: 0,
        empty_checks: 0,
    };
    c.node(&root)?;
    c.emit(Op::Match);
    let (mask, nullable) = first_bytes(&root);
    if !nullable {
        c.program.first_bytes = Some(mask);
    }
    let mut req = Vec::new();
    required_bytes(&root, &mut req);
    req.retain(|m| m.count() <= 64);
    req.sort_by_key(ByteMask::count);
    req.dedup();
    req.truncate(4);
    c.program.required = req;
    Ok(c.program)
}

fn has_capture(node: &Node) -> bool {
    match node {
        Node::Capture(..) => true,
        Node::LookAhead(_, b) | Node::LookBehind(_, _, b) | Node::Atomic(b) => has_capture(b),
        Node::Repeat(r) => has_capture(&r.body),
        Node::Concat(ns) | Node::Alt(ns) => ns.iter().any(has_capture),
        _ => false,
    }
}

fn reduce_lb_branch(node: &mut Node) -> bool {
    let one = |n: &mut Node| match n {
        Node::Repeat(r)
            if matches!(
                r.body.as_ref(),
                Node::Lit(_) | Node::Word(_) | Node::Any(_) | Node::Class(_) | Node::Backref(_)
            ) =>
        {
            r.upper = Some(r.lower);
            r.lower == 0
        }
        _ => false,
    };
    match node {
        Node::Repeat(_) => {
            one(node);
            false
        }
        Node::Concat(ns) => !ns.is_empty() && ns.iter_mut().all(one),
        _ => false,
    }
}

fn char_length(node: &Node, level: u32) -> Result<(u32, u32, bool, bool), Error> {
    let lvl = level + 1;
    let (min, max, sure) = match node {
        Node::Concat(ns) => {
            let mut acc = (0_u32, 0_u32, true);
            for n in ns {
                let (lo, hi, s, _) = char_length(n, lvl)?;
                acc = (
                    acc.0.saturating_add(lo),
                    acc.1.saturating_add(hi),
                    acc.2 && s,
                );
            }
            acc
        }
        Node::Alt(ns) => {
            let (mut lo, mut hi, mut sure, _) = char_length(&ns[0], lvl)?;
            let mut fixed = lo == hi && lo != INFINITE;
            for n in &ns[1..] {
                let (olo, ohi, osure, _) = char_length(n, lvl)?;
                fixed &= olo == ohi && olo != INFINITE;
                if lo > olo {
                    (lo, sure) = (olo, osure);
                } else if lo == olo && osure {
                    sure = true;
                }
                hi = hi.max(ohi);
            }
            if (lo != hi || lo == INFINITE) && fixed && lvl == 1 {
                return Ok((lo, hi, sure, true));
            }
            (lo, hi, sure)
        }
        Node::Lit(s) => {
            let n = s.chars().count() as u32;
            (n, n, true)
        }
        Node::Empty | Node::Fail => (0, 0, true),
        Node::Class(_) | Node::Word(_) | Node::Any(_) => (1, 1, true),
        Node::Repeat(r) if r.upper == Some(0) => (0, 0, true),
        Node::Repeat(r) => {
            let (lo, hi, sure, _) = char_length(&r.body, lvl)?;
            (
                lo.saturating_mul(r.lower),
                r.upper.map_or(INFINITE, |u| hi.saturating_mul(u)),
                sure,
            )
        }
        Node::Capture(_, b) => {
            let (lo, hi, _, _) = char_length(b, lvl)?;
            (lo, hi, false)
        }
        Node::Atomic(b) => {
            let (lo, hi, sure, _) = char_length(b, lvl)?;
            (lo, hi, sure)
        }
        Node::Anchor(_) | Node::LookAhead(..) | Node::LookBehind(..) => (0, 0, false),
        Node::Backref(_) => return Err(Error("backreference in look-behind")),
    };
    Ok((min, max, sure, false))
}

fn resolve_lookbehinds(node: &mut Node) -> Result<(), Error> {
    match node {
        Node::Concat(ns) | Node::Alt(ns) => {
            for n in ns {
                resolve_lookbehinds(n)?;
            }
        }
        Node::Capture(_, b) | Node::Atomic(b) | Node::LookAhead(_, b) => resolve_lookbehinds(b)?,
        Node::Repeat(r) => resolve_lookbehinds(&mut r.body)?,
        Node::LookBehind(neg, _, body) => {
            let negated = *neg;
            resolve_lookbehinds(body)?;
            let removed = match body.as_mut() {
                Node::Alt(ns) => ns.iter_mut().any(reduce_lb_branch),
                other => reduce_lb_branch(other),
            };
            if removed {
                return Err(Error("invalid look-behind"));
            }
            let (min, max, sure, top_alt_fixed) = char_length(body, 0)?;
            if (max != INFINITE && max > i32::MAX as u32) || min > i32::MAX as u32 {
                return Err(Error("invalid look-behind"));
            }
            if min == 0 && sure && !has_capture(body) {
                *node = if negated { Node::Fail } else { Node::Empty };
                return Ok(());
            }
            if top_alt_fixed {
                let Node::Alt(bs) = std::mem::replace(body.as_mut(), Node::Empty) else {
                    unreachable!()
                };
                let parts = bs
                    .into_iter()
                    .map(|b| Node::LookBehind(negated, 0, Box::new(b)))
                    .collect();
                *node = if negated {
                    Node::Concat(parts)
                } else {
                    Node::Alt(parts)
                };
                return resolve_lookbehinds(node);
            }
            if min == INFINITE {
                return Err(Error("invalid look-behind"));
            }
            if min != max {
                return Err(Error("variable length look-behind"));
            }
            if let Node::LookBehind(_, len, _) = node {
                *len = min;
            }
        }
        _ => {}
    }
    Ok(())
}

fn min_byte_length(node: &Node) -> usize {
    match node {
        Node::Lit(s) => s.len(),
        Node::Class(_) | Node::Word(_) | Node::Any(_) => 1,
        Node::Capture(_, b) | Node::Atomic(b) => min_byte_length(b),
        Node::Repeat(r) => min_byte_length(&r.body).saturating_mul(r.lower as usize),
        Node::Concat(ns) => ns
            .iter()
            .map(min_byte_length)
            .fold(0, usize::saturating_add),
        Node::Alt(ns) => ns.iter().map(min_byte_length).min().unwrap_or(0),
        _ => 0,
    }
}

struct Compiler {
    program: Program,
    marks: u32,
    empty_checks: u32,
}

impl Compiler {
    fn pos(&self) -> u32 {
        self.program.ops.len() as u32
    }

    fn emit(&mut self, op: Op) -> u32 {
        let p = self.pos();
        self.program.ops.push(op);
        p
    }

    fn patch(&mut self, at: u32, target: u32) {
        let slot = &mut self.program.ops[at as usize];
        *slot = match *slot {
            Op::Push(_) => Op::Push(target),
            Op::Jump(_) => Op::Jump(target),
            Op::Repeat(id, g, _) => Op::Repeat(id, g, target),
            other => unreachable!("cannot patch {other:?}"),
        };
    }

    fn compile_look(
        &mut self,
        negated: bool,
        step_back: u32,
        restore: bool,
        body: &Node,
    ) -> Result<(), Error> {
        self.marks += 1;
        let id = self.marks;
        let push = negated.then(|| self.emit(Op::Push(0)));
        self.emit(Op::Mark(id));
        if step_back != 0 {
            self.emit(Op::StepBack(step_back));
        }
        self.node(body)?;
        if let Some(push) = push {
            self.emit(Op::PopTo(id));
            self.emit(Op::Pop);
            self.emit(Op::Fail);
            self.patch(push, self.pos());
        } else {
            self.emit(Op::Cut(id, restore));
        }
        Ok(())
    }

    fn node(&mut self, node: &Node) -> Result<(), Error> {
        match node {
            Node::Empty => {}
            Node::Fail => _ = self.emit(Op::Fail),
            Node::Lit(s) if !s.is_empty() => {
                let start = self.program.literals.len() as u32;
                self.program.literals.extend_from_slice(s.as_bytes());
                self.emit(Op::Lit(start, s.len() as u32));
            }
            Node::Lit(_) => {}
            Node::Class(c) => {
                self.program.sets.push(CompiledSet::new(&resolved(c)));
                self.emit(Op::Set((self.program.sets.len() - 1) as u32));
            }
            Node::Word(neg) => _ = self.emit(Op::Word(*neg)),
            Node::Any(ml) => _ = self.emit(Op::Any(*ml)),
            Node::Anchor(a) => _ = self.emit(Op::Assert(*a)),
            Node::LookAhead(neg, b) => self.compile_look(*neg, 0, true, b)?,
            Node::LookBehind(neg, len, b) => self.compile_look(*neg, *len, false, b)?,
            Node::Atomic(b) => self.compile_look(false, 0, false, b)?,
            Node::Backref(g) => {
                if *g == 0 || *g > self.program.groups {
                    return Err(Error("invalid backref"));
                }
                self.emit(Op::Backref(*g as u32));
            }
            Node::Capture(g, b) => {
                self.emit(Op::Capture(*g as u32, true));
                self.node(b)?;
                self.emit(Op::Capture(*g as u32, false));
            }
            Node::Concat(ns) => {
                for n in ns {
                    self.node(n)?;
                }
            }
            Node::Alt(ns) => {
                let mut jumps = Vec::with_capacity(ns.len());
                for (i, n) in ns.iter().enumerate() {
                    if i + 1 < ns.len() {
                        let push = self.emit(Op::Push(0));
                        self.node(n)?;
                        jumps.push(self.emit(Op::Jump(0)));
                        self.patch(push, self.pos());
                    } else {
                        self.node(n)?;
                    }
                }
                let end = self.pos();
                for j in jumps {
                    self.patch(j, end);
                }
            }
            Node::Repeat(r) => self.repeat(r)?,
        }
        Ok(())
    }

    fn checked_body(&mut self, r: &Repeat) -> Result<(), Error> {
        if r.upper == Some(r.lower) || min_byte_length(&r.body) > 0 {
            return self.node(&r.body);
        }
        let id = self.empty_checks;
        self.empty_checks += 1;
        self.emit(Op::EmptyStart(id));
        self.node(&r.body)?;
        self.emit(Op::EmptyEnd(id));
        Ok(())
    }

    fn repeat(&mut self, r: &Repeat) -> Result<(), Error> {
        if r.upper == Some(0) || matches!(r.body.as_ref(), Node::Empty) {
            return Ok(());
        }
        match (r.lower, r.upper, r.greedy) {
            (0 | 1, None, true) => {
                let entry = (r.lower == 1).then(|| self.emit(Op::Jump(0)));
                let push = self.emit(Op::Push(0));
                if let Some(j) = entry {
                    self.patch(j, self.pos());
                }
                self.checked_body(r)?;
                self.emit(Op::Jump(push));
                self.patch(push, self.pos());
            }
            (0 | 1, None, false) => {
                let skip = (r.lower == 0).then(|| self.emit(Op::Jump(0)));
                let body = self.pos();
                self.checked_body(r)?;
                let push = self.emit(Op::Push(body));
                if let Some(s) = skip {
                    self.patch(s, push);
                }
            }
            _ => {
                let id = self.program.repeats.len() as u32;
                let start = self.emit(Op::Repeat(id, r.greedy, 0));
                let body = self.pos();
                self.program
                    .repeats
                    .push(RepeatRange(r.lower, r.upper, body));
                self.checked_body(r)?;
                self.emit(Op::RepeatInc(id, r.greedy));
                self.patch(start, self.pos());
            }
        }
        Ok(())
    }
}

fn resolved(c: &Class) -> CodePointSet {
    if c.negated {
        c.set.complement()
    } else {
        c.set.clone()
    }
}

fn add_set_bytes(mask: &mut ByteMask, ranges: &[(u32, u32)]) {
    const BOUNDS: [(u32, u32); 5] = [
        (0, 0x7F),
        (0x80, 0x7FF),
        (0x800, 0xD7FF),
        (0xE000, 0xFFFF),
        (0x1_0000, 0x10_FFFF),
    ];
    let lead = |c: u32| {
        let mut buf = [0_u8; 4];
        char::from_u32(c).expect("scalar").encode_utf8(&mut buf);
        buf[0]
    };
    for &(first, last) in ranges {
        for (lo, hi) in BOUNDS {
            let (from, to) = (first.max(lo), last.min(hi));
            if from <= to {
                for b in lead(from)..=lead(to) {
                    mask.add(b);
                }
            }
        }
    }
}

fn word_first_bytes(negated: bool) -> ByteMask {
    static WORD: OnceLock<[ByteMask; 2]> = OnceLock::new();
    WORD.get_or_init(|| {
        let mut set = CodePointSet::from_iter(unicode::WORD);
        for c in LATIN1_NUMBER_WORDS {
            set.add(c);
        }
        let (mut w, mut nw) = (ByteMask::default(), ByteMask::default());
        add_set_bytes(&mut w, set.ranges());
        add_set_bytes(&mut nw, set.complement().ranges());
        [w, nw]
    })[usize::from(negated)]
}

fn first_bytes(node: &Node) -> (ByteMask, bool) {
    let mut mask = ByteMask::default();
    match node {
        Node::Empty | Node::Anchor(_) | Node::LookAhead(..) | Node::LookBehind(..) => (mask, true),
        Node::Fail => (mask, false),
        Node::Backref(_) => (ByteMask(LEAD_BYTES), true),
        Node::Lit(s) => match s.as_bytes().first() {
            Some(&b) => {
                mask.add(b);
                (mask, false)
            }
            None => (mask, true),
        },
        Node::Class(c) => {
            add_set_bytes(&mut mask, resolved(c).ranges());
            (mask, false)
        }
        Node::Word(neg) => (word_first_bytes(*neg), false),
        Node::Any(ml) => {
            let mut b = LEAD_BYTES;
            if !ml {
                b[0] &= !(1 << b'\n');
            }
            (ByteMask(b), false)
        }
        Node::Capture(_, b) | Node::Atomic(b) => first_bytes(b),
        Node::Repeat(r) => {
            let (m, null) = first_bytes(&r.body);
            (m, null || r.lower == 0)
        }
        Node::Concat(ns) => {
            for n in ns {
                let (m, null) = first_bytes(n);
                mask.or(m);
                if !null {
                    return (mask, false);
                }
            }
            (mask, true)
        }
        Node::Alt(ns) => {
            let mut null = false;
            for n in ns {
                let (m, n_null) = first_bytes(n);
                mask.or(m);
                null |= n_null;
            }
            (mask, null)
        }
    }
}

fn required_bytes(node: &Node, sets: &mut Vec<ByteMask>) {
    match node {
        Node::Lit(s) => {
            if let Some(&b) = s.as_bytes().first() {
                let mut m = ByteMask::default();
                m.add(b);
                sets.push(m);
            }
        }
        Node::Class(_) | Node::Word(_) => sets.push(first_bytes(node).0),
        Node::Concat(ns) => ns.iter().for_each(|n| required_bytes(n, sets)),
        Node::Alt(ns) => {
            let mut union = ByteMask::default();
            for n in ns {
                let mut branch = Vec::new();
                required_bytes(n, &mut branch);
                let Some(&first) = branch.first() else { return };
                union.or(first);
            }
            sets.push(union);
        }
        Node::Repeat(r) if r.lower > 0 => required_bytes(&r.body, sets),
        Node::Capture(_, b) | Node::Atomic(b) | Node::LookAhead(false, b) => {
            required_bytes(b, sets)
        }
        _ => {}
    }
}

#[derive(Clone, Copy)]
enum Frame {
    Alt(u32, usize),
    Cap(u32, usize, usize),
    Empty(u32, usize),
    Mark(u32, usize),
    Rep(u32, u32),
    Void,
}

#[derive(Default)]
pub(crate) struct Searcher {
    stack: Vec<Frame>,
    starts: Vec<usize>,
    ends: Vec<usize>,
}

fn is_word(ch: char) -> bool {
    if ch.is_ascii() {
        return ch.is_ascii_alphanumeric() || ch == '_';
    }
    let c = ch as u32;
    (c < 0x100 && LATIN1_NUMBER_WORDS.contains(&c)) || unicode::contains_word(c)
}

#[inline]
fn char_at(text: &str, pos: usize) -> Option<char> {
    text[pos..].chars().next()
}

fn assertion(anchor: Anchor, text: &str, pos: usize, search_start: usize) -> bool {
    let (bytes, end) = (text.as_bytes(), text.len());
    let wb = || {
        char_at(text, pos).is_some_and(is_word)
            != text[..pos].chars().next_back().is_some_and(is_word)
    };
    match anchor {
        Anchor::BeginLine => pos == 0 || (pos != end && bytes[pos - 1] == b'\n'),
        Anchor::EndLine => pos == end || bytes[pos] == b'\n',
        Anchor::BeginBuffer => pos == 0,
        Anchor::EndBuffer => pos == end,
        Anchor::SemiEndBuffer => pos == end || (bytes[pos] == b'\n' && pos + 1 == end),
        Anchor::BeginPosition => pos == search_start,
        Anchor::WordBoundary => wb(),
        Anchor::NotWordBoundary => !wb(),
    }
}

impl Searcher {
    pub(super) fn search(
        &mut self,
        program: &Program,
        text: &str,
        start: usize,
        region: &mut Region,
    ) -> Result<bool, SearchError> {
        let regs = program.groups + 1;
        self.starts.resize(regs, UNSET);
        self.ends.resize(regs, UNSET);
        let bytes = text.as_bytes();
        if program
            .required
            .iter()
            .any(|r| !bytes[start..].iter().any(|&b| r.contains(b)))
        {
            return Ok(false);
        }
        let mut pos = start;
        loop {
            if let Some(first) = &program.first_bytes {
                let Some(off) = bytes[pos..].iter().position(|&b| first.contains(b)) else {
                    return Ok(false);
                };
                pos += off;
            }
            if let Some(end) = self.match_at(program, text, start, pos)? {
                region.positions.clear();
                region.positions.push(Some((pos, end)));
                for g in 1..regs {
                    let (s, e) = (self.starts[g], self.ends[g]);
                    region
                        .positions
                        .push((s != UNSET && e != UNSET).then_some((s, e)));
                }
                return Ok(true);
            }
            let Some(ch) = char_at(text, pos) else {
                return Ok(false);
            };
            pos += ch.len_utf8();
        }
    }

    fn fail(&mut self, retries: &mut u64) -> Result<Option<(u32, usize)>, SearchError> {
        while let Some(frame) = self.stack.pop() {
            match frame {
                Frame::Alt(pc, pos) => {
                    *retries += 1;
                    if *retries >= RETRY_LIMIT_IN_MATCH {
                        return Err(SearchError::RetryLimitInMatch);
                    }
                    return Ok(Some((pc, pos)));
                }
                Frame::Cap(g, s, e) => (self.starts[g as usize], self.ends[g as usize]) = (s, e),
                _ => {}
            }
        }
        Ok(None)
    }

    fn match_at(
        &mut self,
        program: &Program,
        text: &str,
        search_start: usize,
        start: usize,
    ) -> Result<Option<usize>, SearchError> {
        self.stack.clear();
        self.starts.fill(UNSET);
        self.ends.fill(UNSET);
        let bytes = text.as_bytes();
        let (mut pc, mut pos, mut retries) = (0_u32, start, 0_u64);
        loop {
            let mut next_pc = pc + 1;
            let matched = match program.ops[pc as usize] {
                Op::Lit(s, len) => {
                    let lit = &program.literals[s as usize..(s + len) as usize];
                    bytes[pos..]
                        .starts_with(lit)
                        .then(|| pos += lit.len())
                        .is_some()
                }
                op @ (Op::Set(_) | Op::Word(_) | Op::Any(_)) => char_at(text, pos)
                    .filter(|&c| match op {
                        Op::Set(i) => program.sets[i as usize].contains(c as u32),
                        Op::Word(neg) => is_word(c) != neg,
                        Op::Any(ml) => ml || c != '\n',
                        _ => unreachable!(),
                    })
                    .map(|c| pos += c.len_utf8())
                    .is_some(),
                Op::Push(t) => {
                    self.stack.push(Frame::Alt(t, pos));
                    true
                }
                Op::Jump(t) => {
                    next_pc = t;
                    true
                }
                Op::Capture(g, is_start) => {
                    let i = g as usize;
                    self.stack.push(Frame::Cap(g, self.starts[i], self.ends[i]));
                    if is_start {
                        self.starts[i] = pos;
                    } else {
                        self.ends[i] = pos;
                    }
                    true
                }
                Op::Backref(g) => {
                    let (gs, ge) = (self.starts[g as usize], self.ends[g as usize]);
                    gs != UNSET
                        && ge != UNSET
                        && (ge <= gs
                            || bytes[pos..]
                                .starts_with(&bytes[gs..ge])
                                .then(|| pos += ge - gs)
                                .is_some())
                }
                Op::EmptyStart(id) => {
                    self.stack.push(Frame::Empty(id, pos));
                    true
                }
                Op::EmptyEnd(id) => {
                    if self.stack.iter().rev().find_map(|&f| match f {
                        Frame::Empty(fid, p) if fid == id => Some(p),
                        _ => None,
                    }) == Some(pos)
                    {
                        next_pc += 1;
                    }
                    true
                }
                Op::Mark(id) => {
                    self.stack.push(Frame::Mark(id, pos));
                    true
                }
                Op::Cut(id, restore) => {
                    for frame in self.stack.iter_mut().rev() {
                        match *frame {
                            Frame::Mark(fid, p) if fid == id => {
                                *frame = Frame::Void;
                                if restore {
                                    pos = p;
                                }
                                break;
                            }
                            Frame::Alt(..) | Frame::Empty(..) => *frame = Frame::Void,
                            _ => {}
                        }
                    }
                    true
                }
                Op::PopTo(id) => {
                    while let Some(frame) = self.stack.pop() {
                        match frame {
                            Frame::Mark(fid, _) if fid == id => break,
                            Frame::Cap(g, s, e) => {
                                (self.starts[g as usize], self.ends[g as usize]) = (s, e)
                            }
                            _ => {}
                        }
                    }
                    true
                }
                Op::Pop => {
                    self.stack.pop().expect("frame");
                    true
                }
                Op::Fail => false,
                Op::StepBack(chars) => text[..pos]
                    .char_indices()
                    .rev()
                    .nth(chars as usize - 1)
                    .map(|(i, _)| pos = i)
                    .is_some(),
                Op::Repeat(id, greedy, exit) => {
                    self.stack.push(Frame::Rep(id, 0));
                    if program.repeats[id as usize].0 == 0 {
                        let (alt, go) = if greedy {
                            (exit, next_pc)
                        } else {
                            (next_pc, exit)
                        };
                        self.stack.push(Frame::Alt(alt, pos));
                        next_pc = go;
                    }
                    true
                }
                Op::RepeatInc(id, greedy) => {
                    let RepeatRange(lo, hi, body) = program.repeats[id as usize];
                    let count = self
                        .stack
                        .iter()
                        .rev()
                        .find_map(|&f| match f {
                            Frame::Rep(fid, c) if fid == id => Some(c),
                            _ => None,
                        })
                        .expect("repeat")
                        + 1;
                    if !greedy {
                        self.stack.push(Frame::Rep(id, count));
                    }
                    if !hi.is_some_and(|u| count >= u) {
                        if count >= lo {
                            let (alt, go) = if greedy {
                                (next_pc, body)
                            } else {
                                (body, next_pc)
                            };
                            self.stack.push(Frame::Alt(alt, pos));
                            next_pc = go;
                        } else {
                            next_pc = body;
                        }
                    }
                    if greedy {
                        self.stack.push(Frame::Rep(id, count));
                    }
                    true
                }
                Op::Assert(a) => assertion(a, text, pos, search_start),
                Op::Match => return Ok(Some(pos)),
            };
            if matched {
                pc = next_pc;
            } else {
                match self.fail(&mut retries)? {
                    Some((alt_pc, alt_pos)) => (pc, pos) = (alt_pc, alt_pos),
                    None => return Ok(None),
                }
            }
        }
    }
}
