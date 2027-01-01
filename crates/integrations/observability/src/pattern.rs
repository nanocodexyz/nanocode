use std::fmt;

const POSIX: [(&str, &[(char, char)]); 14] = [
    ("alnum", &[('0', '9'), ('A', 'Z'), ('a', 'z')]),
    ("alpha", &[('A', 'Z'), ('a', 'z')]),
    ("ascii", &[('\0', '\x7f')]),
    ("blank", &[('\t', '\t'), (' ', ' ')]),
    ("cntrl", &[('\0', '\x1f'), ('\x7f', '\x7f')]),
    ("digit", &[('0', '9')]),
    ("graph", &[('!', '~')]),
    ("lower", &[('a', 'z')]),
    ("print", &[(' ', '~')]),
    ("punct", &[('!', '/'), (':', '@'), ('[', '`'), ('{', '~')]),
    ("space", &[('\t', '\r'), (' ', ' ')]),
    ("upper", &[('A', 'Z')]),
    ("word", &[('0', '9'), ('A', 'Z'), ('_', '_'), ('a', 'z')]),
    ("xdigit", &[('0', '9'), ('A', 'F'), ('a', 'f')]),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatternError;

impl fmt::Display for PatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("error building NFA")
    }
}

impl std::error::Error for PatternError {}

#[derive(Clone, Debug)]
enum Atom {
    Char(char),
    Any,
    Class(Vec<(char, char)>, bool),
    Start,
    End,
}

#[derive(Clone, Debug)]
enum Node {
    Empty,
    Atom(Atom),
    Concat(Vec<Self>),
    Alt(Vec<Self>),
    Repeat(Box<Self>, u32, Option<u32>, bool),
}

#[derive(Clone, Debug)]
enum Insn {
    Atom(Atom),
    Split(usize, usize),
    Jump(usize),
    Match,
}

#[derive(Clone, Debug)]
pub struct Pattern(Vec<Insn>);

struct Parser {
    chars: Vec<char>,
    pos: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn eat(&mut self, c: char) -> bool {
        (self.peek() == Some(c)).then(|| self.pos += 1).is_some()
    }

    fn alt(&mut self) -> Result<Node, PatternError> {
        self.depth += 1;
        if self.depth > 250 {
            return Err(PatternError);
        }
        let mut branches = vec![self.concat()?];
        while self.eat('|') {
            branches.push(self.concat()?);
        }
        self.depth -= 1;
        Ok(if branches.len() == 1 {
            branches.remove(0)
        } else {
            Node::Alt(branches)
        })
    }

    fn concat(&mut self) -> Result<Node, PatternError> {
        let mut items = Vec::new();
        while let Some(c) = self.peek()
            && !matches!(c, '|' | ')')
        {
            let atom = self.atom()?;
            items.push(self.repeat(atom)?);
        }
        Ok(match items.len() {
            0 => Node::Empty,
            1 => items.remove(0),
            _ => Node::Concat(items),
        })
    }

    fn atom(&mut self) -> Result<Node, PatternError> {
        match self.next().ok_or(PatternError)? {
            '.' => Ok(Node::Atom(Atom::Any)),
            '^' => Ok(Node::Atom(Atom::Start)),
            '$' => Ok(Node::Atom(Atom::End)),
            '(' => self.group(),
            '[' => self.class(),
            '\\' if self.eat('A') => Ok(Node::Atom(Atom::Start)),
            '\\' if self.eat('z') => Ok(Node::Atom(Atom::End)),
            '\\' => self.escape().map(|c| Node::Atom(Atom::Char(c))),
            '*' | '+' | '?' | '{' => Err(PatternError),
            c => Ok(Node::Atom(Atom::Char(c))),
        }
    }

    fn group(&mut self) -> Result<Node, PatternError> {
        if self.eat('?') {
            match self.next() {
                Some(':') => {}
                Some('P') if self.eat('<') => self.group_name()?,
                Some('<') => self.group_name()?,
                _ => return Err(PatternError),
            }
        }
        let inner = self.alt()?;
        if !self.eat(')') {
            return Err(PatternError);
        }
        Ok(inner)
    }

    fn group_name(&mut self) -> Result<(), PatternError> {
        let mut empty = true;
        loop {
            match self.next() {
                Some('>') if !empty => return Ok(()),
                Some(c) if c == '_' || c.is_ascii_alphanumeric() => empty = false,
                _ => return Err(PatternError),
            }
        }
    }

    fn escape(&mut self) -> Result<char, PatternError> {
        match self.next().ok_or(PatternError)? {
            c @ ('\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^'
            | '$' | '#' | '&' | '-' | '~') => Ok(c),
            'n' => Ok('\n'),
            't' => Ok('\t'),
            'r' => Ok('\r'),
            'f' => Ok('\u{c}'),
            'v' => Ok('\u{b}'),
            'a' => Ok('\u{7}'),
            'x' => {
                let mut d = String::new();
                if self.eat('{') {
                    while !self.eat('}') {
                        match self.next() {
                            Some(c) if c.is_ascii_hexdigit() => d.push(c),
                            _ => return Err(PatternError),
                        }
                    }
                } else {
                    for _ in 0..2 {
                        match self.next() {
                            Some(c) if c.is_ascii_hexdigit() => d.push(c),
                            _ => return Err(PatternError),
                        }
                    }
                }
                (!d.is_empty())
                    .then(|| u32::from_str_radix(&d, 16).ok().and_then(char::from_u32))
                    .flatten()
                    .ok_or(PatternError)
            }
            _ => Err(PatternError),
        }
    }

    fn class_member(&mut self, c: char) -> Result<char, PatternError> {
        match c {
            '\\' => self.escape(),
            '[' => Err(PatternError),
            '&' | '~' | '-' if self.peek() == Some(c) => Err(PatternError),
            c => Ok(c),
        }
    }

    fn class(&mut self) -> Result<Node, PatternError> {
        let neg = self.eat('^');
        let mut ranges = Vec::new();
        let mut first = true;
        loop {
            let next = self.next().ok_or(PatternError)?;
            if next == ']' && !first {
                return Ok(Node::Atom(Atom::Class(ranges, neg)));
            }
            first = false;
            if next == '[' {
                if self.eat(':') {
                    let start = self.pos;
                    while self.peek().is_some_and(|c| c.is_ascii_lowercase()) {
                        self.pos += 1;
                    }
                    let name: String = self.chars[start..self.pos].iter().collect();
                    if !self.eat(':') || !self.eat(']') {
                        return Err(PatternError);
                    }
                    let (_, r) = POSIX.iter().find(|(k, _)| *k == name).ok_or(PatternError)?;
                    ranges.extend_from_slice(r);
                } else if let Node::Atom(Atom::Class(nested, false)) = self.class()? {
                    ranges.extend(nested);
                } else {
                    return Err(PatternError);
                }
                continue;
            }
            let lo = self.class_member(next)?;
            let hi = if self.peek() == Some('-')
                && self.chars.get(self.pos + 1).is_some_and(|&c| c != ']')
            {
                self.pos += 1;
                let ch = self.next().ok_or(PatternError)?;
                self.class_member(ch)?
            } else {
                lo
            };
            if hi < lo {
                return Err(PatternError);
            }
            ranges.push((lo, hi));
        }
    }

    fn number(&mut self) -> Result<u32, PatternError> {
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
        }
        self.chars[start..self.pos]
            .iter()
            .collect::<String>()
            .parse()
            .map_err(|_| PatternError)
    }

    fn repeat(&mut self, atom: Node) -> Result<Node, PatternError> {
        let (min, max) = match self.peek() {
            Some('*') => {
                self.pos += 1;
                (0, None)
            }
            Some('+') => {
                self.pos += 1;
                (1, None)
            }
            Some('?') => {
                self.pos += 1;
                (0, Some(1))
            }
            Some('{') => {
                self.pos += 1;
                let min = self.number()?;
                let max = match self.next() {
                    Some('}') => Some(min),
                    Some(',') if self.eat('}') => None,
                    Some(',') => {
                        let m = self.number()?;
                        if !self.eat('}') {
                            return Err(PatternError);
                        }
                        Some(m)
                    }
                    _ => return Err(PatternError),
                };
                if max.is_some_and(|m| m < min) {
                    return Err(PatternError);
                }
                (min, max)
            }
            _ => return Ok(atom),
        };
        let greedy = !self.eat('?');
        if matches!(self.peek(), Some('*' | '+' | '?' | '{')) {
            return Err(PatternError);
        }
        Ok(Node::Repeat(Box::new(atom), min, max, greedy))
    }
}

struct Compiler(Vec<Insn>);

impl Compiler {
    fn push(&mut self, insn: Insn) -> Result<usize, PatternError> {
        if self.0.len() >= 65_536 {
            return Err(PatternError);
        }
        self.0.push(insn);
        Ok(self.0.len() - 1)
    }

    fn set_split(&mut self, at: usize, greedy: bool, body: usize, skip: usize) {
        self.0[at] = if greedy {
            Insn::Split(body, skip)
        } else {
            Insn::Split(skip, body)
        };
    }

    fn compile(&mut self, node: &Node) -> Result<(), PatternError> {
        match node {
            Node::Empty => {}
            Node::Atom(a) => {
                self.push(Insn::Atom(a.clone()))?;
            }
            Node::Concat(items) => {
                for i in items {
                    self.compile(i)?;
                }
            }
            Node::Alt(branches) => {
                let mut jumps = Vec::new();
                let (last, rest) = branches.split_last().expect("non-empty");
                for b in rest {
                    let s = self.push(Insn::Split(0, 0))?;
                    self.compile(b)?;
                    jumps.push(self.push(Insn::Jump(0))?);
                    self.0[s] = Insn::Split(s + 1, self.0.len());
                }
                self.compile(last)?;
                let end = self.0.len();
                for j in jumps {
                    self.0[j] = Insn::Jump(end);
                }
            }
            Node::Repeat(n, min, Some(max), greedy) => {
                for _ in 0..*min {
                    self.compile(n)?;
                }
                let mut splits = Vec::new();
                for _ in *min..*max {
                    splits.push(self.push(Insn::Split(0, 0))?);
                    self.compile(n)?;
                }
                let skip = self.0.len();
                for s in splits {
                    self.set_split(s, *greedy, s + 1, skip);
                }
            }
            Node::Repeat(n, min, None, greedy) => {
                if *min == 0 && !matches_empty(n) {
                    let s = self.push(Insn::Split(0, 0))?;
                    self.compile(n)?;
                    self.push(Insn::Jump(s))?;
                    let skip = self.0.len();
                    self.set_split(s, *greedy, s + 1, skip);
                    return Ok(());
                }
                let q = (*min == 0)
                    .then(|| self.push(Insn::Split(0, 0)))
                    .transpose()?;
                for _ in 1..*min {
                    self.compile(n)?;
                }
                let start = self.0.len();
                self.compile(n)?;
                let plus = self.push(Insn::Split(0, 0))?;
                let end = self.0.len();
                self.set_split(plus, *greedy, start, end);
                if let Some(q) = q {
                    self.set_split(q, *greedy, start, end);
                }
            }
        }
        Ok(())
    }
}

fn matches_empty(node: &Node) -> bool {
    match node {
        Node::Empty | Node::Atom(Atom::Start | Atom::End) => true,
        Node::Atom(_) => false,
        Node::Concat(items) => items.iter().all(matches_empty),
        Node::Alt(branches) => branches.iter().any(matches_empty),
        Node::Repeat(n, min, _, _) => *min == 0 || matches_empty(n),
    }
}

impl Pattern {
    pub fn new(pattern: &str) -> Result<Self, PatternError> {
        let mut p = Parser {
            chars: pattern.chars().collect(),
            pos: 0,
            depth: 0,
        };
        let node = p.alt()?;
        if p.pos != p.chars.len() {
            return Err(PatternError);
        }
        let mut c = Compiler(Vec::new());
        c.compile(&node)?;
        c.push(Insn::Match)?;
        Ok(Self(c.0))
    }

    #[must_use]
    pub fn matches(&self, text: &str) -> bool {
        let mut run = Run::new(&self.0);
        text.chars().all(|c| run.step(c)) && run.finish()
    }

    #[must_use]
    pub fn debug_matches(&self, value: &dyn fmt::Debug) -> bool {
        use fmt::Write as _;
        struct W<'a, 'b>(&'a mut Run<'b>, bool);
        impl fmt::Write for W<'_, '_> {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                for c in s.chars() {
                    if self.1 {
                        break;
                    }
                    self.1 = !self.0.step(c);
                }
                Ok(())
            }
        }
        let mut run = Run::new(&self.0);
        let mut w = W(&mut run, false);
        write!(w, "{value:?}").expect("pattern writer");
        !w.1 && run.finish()
    }
}

struct Run<'a> {
    program: &'a [Insn],
    threads: Vec<usize>,
    seen: Vec<bool>,
    stack: Vec<usize>,
    matched: bool,
    matched_here: bool,
    pos: usize,
}

impl<'a> Run<'a> {
    fn new(program: &'a [Insn]) -> Self {
        let n = program.len();
        let mut run = Self {
            program,
            threads: Vec::with_capacity(n),
            seen: vec![false; n],
            stack: Vec::with_capacity(n),
            matched: false,
            matched_here: false,
            pos: 0,
        };
        (run.threads, run.matched_here) = run.closure(&[], true, true, false);
        run
    }

    fn closure(
        &mut self,
        from: &[usize],
        start: bool,
        at_start: bool,
        at_end: bool,
    ) -> (Vec<usize>, bool) {
        self.seen.fill(false);
        let mut threads = Vec::new();
        for s in from
            .iter()
            .copied()
            .chain((start && !self.matched).then_some(0))
        {
            self.stack.clear();
            self.stack.push(s);
            while let Some(pc) = self.stack.pop() {
                if std::mem::replace(&mut self.seen[pc], true) {
                    continue;
                }
                match &self.program[pc] {
                    Insn::Split(a, b) => {
                        self.stack.push(*b);
                        self.stack.push(*a);
                    }
                    Insn::Jump(t) => self.stack.push(*t),
                    Insn::Atom(Atom::Start) => {
                        if at_start {
                            self.stack.push(pc + 1);
                        }
                    }
                    Insn::Atom(Atom::End) if at_end => self.stack.push(pc + 1),
                    Insn::Match => {
                        self.matched = true;
                        return (threads, true);
                    }
                    Insn::Atom(_) => threads.push(pc),
                }
            }
        }
        (threads, false)
    }

    fn step(&mut self, ch: char) -> bool {
        let next: Vec<_> = self
            .threads
            .iter()
            .copied()
            .filter(|&pc| match &self.program[pc] {
                Insn::Atom(Atom::Char(c)) => *c == ch,
                Insn::Atom(Atom::Any) => ch != '\n',
                Insn::Atom(Atom::Class(r, neg)) => {
                    r.iter().any(|(lo, hi)| (*lo..=*hi).contains(&ch)) != *neg
                }
                Insn::Atom(Atom::End) => false,
                _ => unreachable!(),
            })
            .map(|pc| pc + 1)
            .collect();
        self.pos += 1;
        (self.threads, self.matched_here) = self.closure(&next, true, false, false);
        !self.threads.is_empty() || self.matched_here || !self.matched
    }

    fn finish(mut self) -> bool {
        if self.matched_here {
            return true;
        }
        let waiting: Vec<_> = self
            .threads
            .iter()
            .copied()
            .filter(|&pc| matches!(self.program[pc], Insn::Atom(Atom::End)))
            .map(|pc| pc + 1)
            .collect();
        let at_start = self.pos == 0;
        self.closure(&waiting, false, at_start, true).1
    }
}
