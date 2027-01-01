use super::{
    Anchor, Class, CodePointSet, Error, Node, Repeat, fold_class, unicode, unravel_ignore_case,
};

#[derive(Clone, Copy, Default)]
struct Options {
    ignore_case: bool,
    extend: bool,
    multiline: bool,
}

#[derive(Clone, Copy)]
struct RepeatSpec {
    lower: u32,
    upper: Option<u32>,
    greedy: bool,
    possessive: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClassState {
    Start,
    Value(u32),
    Prop,
    Range(u32),
    Complete,
}

enum EscAtom {
    Char(char),
    Set(CodePointSet, bool),
    Word(bool),
}

struct Parser<'a> {
    pattern: &'a str,
    pos: usize,
    options: Options,
    lb_neg: Option<bool>,
    groups: usize,
    names: Vec<(&'a str, Vec<usize>)>,
    depth: u32,
}

pub(super) fn parse(pattern: &str) -> Result<(Node, usize), Error> {
    let mut p = Parser {
        pattern,
        pos: 0,
        options: Options::default(),
        lb_neg: None,
        groups: 0,
        names: Vec::new(),
        depth: 0,
    };
    let root = p.alternatives(false)?;
    if p.pos < p.pattern.len() {
        return Err(Error("unmatched close parenthesis"));
    }
    Ok((root, p.groups))
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<char> {
        self.pattern[self.pos..].chars().next()
    }

    fn eat(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.pos += expected.len_utf8();
            true
        } else {
            false
        }
    }

    fn next_char(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    const fn enter(&mut self) -> Result<(), Error> {
        self.depth += 1;
        if self.depth > 4_096 {
            return Err(Error("parse depth limit"));
        }
        Ok(())
    }

    fn skip_ignored(&mut self) -> Result<(), Error> {
        loop {
            if self.pattern[self.pos..].starts_with("(?#") {
                self.pos += 3;
                loop {
                    match self.next_char() {
                        None => return Err(Error("end pattern in group")),
                        Some('\\') => _ = self.next_char(),
                        Some(')') => break,
                        Some(_) => {}
                    }
                }
                continue;
            }
            if !self.options.extend {
                return Ok(());
            }
            match self.peek() {
                Some(' ' | '\t' | '\n' | '\r' | '\u{c}') => self.pos += 1,
                Some('#') => while self.next_char().is_some_and(|c| c != '\n') {},
                _ => return Ok(()),
            }
        }
    }

    fn scan_radix(
        &mut self,
        radix: u32,
        min: usize,
        max: usize,
        i32_cap: bool,
    ) -> Result<(u32, usize), Error> {
        let (mut val, mut n) = (0_u32, 0);
        while n < max {
            let Some(d) = self
                .peek()
                .filter(char::is_ascii)
                .and_then(|c| c.to_digit(radix))
            else {
                break;
            };
            self.pos += 1;
            n += 1;
            val = val
                .checked_mul(radix)
                .and_then(|v| v.checked_add(d))
                .filter(|&v| !i32_cap || i32::try_from(v).is_ok())
                .ok_or(Error("number too big"))?;
        }
        if n < min {
            return Err(Error("invalid code point"));
        }
        Ok((val, n))
    }

    fn scan_number(&mut self) -> Result<Option<u32>, Error> {
        let (v, n) = self.scan_radix(10, 0, usize::MAX, true)?;
        Ok((n > 0).then_some(v))
    }

    fn scan_delimited(&mut self, opening: char) -> Result<&'a str, Error> {
        let closing = if opening == '<' { '>' } else { '\'' };
        let start = self.pos;
        loop {
            match self.next_char() {
                None => return Err(Error("invalid group name")),
                Some(c) if c == closing => {
                    return Ok(&self.pattern[start..self.pos - closing.len_utf8()]);
                }
                Some(_) => {}
            }
        }
    }

    fn alternatives(&mut self, in_group: bool) -> Result<Node, Error> {
        self.enter()?;
        let saved = self.options;
        let mut branches = vec![self.branch(in_group)?];
        loop {
            self.skip_ignored()?;
            if !self.eat('|') {
                break;
            }
            branches.push(self.branch(in_group)?);
        }
        if in_group && !self.eat(')') {
            return Err(Error("unmatched parenthesis"));
        }
        self.options = saved;
        self.depth -= 1;
        Ok(if branches.len() == 1 {
            branches.pop().expect("one")
        } else {
            Node::Alt(branches)
        })
    }

    fn flush_ic(&self, ic_buf: &mut String, nodes: &mut Vec<Node>) -> Result<(), Error> {
        if !ic_buf.is_empty() {
            match unravel_ignore_case(&std::mem::take(ic_buf), self.lb_neg.is_some())? {
                Node::Concat(parts) => nodes.extend(parts),
                other => nodes.push(other),
            }
        }
        Ok(())
    }

    fn branch(&mut self, in_group: bool) -> Result<Node, Error> {
        self.enter()?;
        let (mut nodes, mut ic_buf) = (Vec::<Node>::new(), String::new());
        loop {
            self.skip_ignored()?;
            match self.peek() {
                None | Some('|') => break,
                Some(')') if in_group => break,
                Some(')') => return Err(Error("unmatched close parenthesis")),
                _ => {}
            }
            let prev_ic = self.options.ignore_case;
            let Some((atom, is_lit)) = self.atom()? else {
                if self.options.ignore_case != prev_ic {
                    self.flush_ic(&mut ic_buf, &mut nodes)?;
                }
                continue;
            };
            self.skip_ignored()?;
            let mut q = self.try_quantifier()?;
            if is_lit
                && self.options.ignore_case
                && q.is_none()
                && let Node::Lit(s) = atom
            {
                ic_buf.push_str(&s);
                continue;
            }
            self.flush_ic(&mut ic_buf, &mut nodes)?;
            let mut node = if is_lit
                && self.options.ignore_case
                && let Node::Lit(s) = atom
            {
                unravel_ignore_case(&s, self.lb_neg.is_some())?
            } else {
                atom
            };
            while let Some(spec) = q {
                self.enter()?;
                if invalid_quantifier_target(&node) {
                    return Err(Error("repeat target invalid"));
                }
                let r = assign_quantifier(spec, node)?;
                node = if spec.possessive {
                    Node::Atomic(Box::new(r))
                } else {
                    r
                };
                self.depth -= 1;
                self.skip_ignored()?;
                q = self.try_quantifier()?;
            }
            if let (Some(Node::Lit(prev)), Node::Lit(s)) = (nodes.last_mut(), &node) {
                prev.push_str(s);
            } else {
                nodes.push(node);
            }
        }
        self.flush_ic(&mut ic_buf, &mut nodes)?;
        self.depth -= 1;
        Ok(match nodes.len() {
            0 => Node::Empty,
            1 => nodes.pop().expect("one"),
            _ => Node::Concat(nodes),
        })
    }

    fn atom(&mut self) -> Result<Option<(Node, bool)>, Error> {
        let ch = self.next_char().expect("peeked");
        Ok(Some(match ch {
            '\\' => return self.escape().map(Some),
            '.' => (Node::Any(self.options.multiline), false),
            '^' => (Node::Anchor(Anchor::BeginLine), false),
            '$' => (Node::Anchor(Anchor::EndLine), false),
            '[' => {
                let c = self.class()?;
                (
                    if self.options.ignore_case {
                        fold_class(c)
                    } else {
                        Node::Class(c)
                    },
                    false,
                )
            }
            '(' => return Ok(self.group()?.map(|n| (n, false))),
            '*' | '+' | '?' => return Err(Error("repeat target missing")),
            '{' => {
                let start = self.pos;
                if self.try_interval()?.is_some() {
                    return Err(Error("repeat target missing"));
                }
                self.pos = start;
                (Node::Lit("{".to_owned()), true)
            }
            other => (Node::Lit(other.to_string()), true),
        }))
    }

    fn try_quantifier(&mut self) -> Result<Option<RepeatSpec>, Error> {
        let (lower, upper) = match self.peek() {
            Some('*') => (0, None),
            Some('+') => (1, None),
            Some('?') => (0, Some(1)),
            Some('{') => {
                self.pos += 1;
                if let Some(spec) = self.try_interval()? {
                    return Ok(Some(spec));
                }
                self.pos -= 1;
                return Ok(None);
            }
            _ => return Ok(None),
        };
        self.pos += 1;
        let greedy = !self.eat('?');
        let possessive = greedy && self.eat('+');
        Ok(Some(RepeatSpec {
            lower,
            upper,
            greedy,
            possessive,
        }))
    }

    fn try_interval(&mut self) -> Result<Option<RepeatSpec>, Error> {
        let start = self.pos;
        let lo_opt = self.scan_number()?;
        if lo_opt.is_some_and(|v| v > 100_000) {
            return Err(Error("repeat range too big"));
        }
        let lower = lo_opt.unwrap_or(0);
        let (upper, fixed) = if self.eat(',') {
            match self.scan_number()? {
                Some(u) if u > 100_000 => return Err(Error("repeat range too big")),
                Some(u) => (Some(u), false),
                None if lo_opt.is_none() => {
                    self.pos = start;
                    return Ok(None);
                }
                None => (None, false),
            }
        } else if lo_opt.is_none() {
            self.pos = start;
            return Ok(None);
        } else {
            (Some(lower), true)
        };
        if !self.eat('}') {
            self.pos = start;
            return Ok(None);
        }
        let (lower, upper, possessive) = match upper {
            Some(u) if lower > u => (u, Some(lower), true),
            _ => (lower, upper, false),
        };
        let greedy = !(!fixed && !possessive && self.eat('?'));
        Ok(Some(RepeatSpec {
            lower,
            upper,
            greedy,
            possessive,
        }))
    }

    fn group(&mut self) -> Result<Option<Node>, Error> {
        if self.pos >= self.pattern.len() {
            return Err(Error("unmatched parenthesis"));
        }
        if self.eat('?') {
            let ch = self.next_char().ok_or(Error("end pattern in group"))?;
            let node = match ch {
                ':' => self.alternatives(true)?,
                '=' | '!' => {
                    if self.lb_neg.is_some() {
                        return Err(Error("invalid look-behind"));
                    }
                    Node::LookAhead(ch == '!', Box::new(self.alternatives(true)?))
                }
                '>' => Node::Atomic(Box::new(self.alternatives(true)?)),
                '\'' => self.named_group('\'')?,
                '<' => match self.next_char().ok_or(Error("unmatched parenthesis"))? {
                    c @ ('=' | '!') => {
                        let neg = c == '!';
                        if neg && self.lb_neg == Some(false) {
                            return Err(Error("invalid look-behind"));
                        }
                        let saved = self.lb_neg;
                        self.lb_neg = Some(neg);
                        let body = self.alternatives(true);
                        self.lb_neg = saved;
                        Node::LookBehind(neg, 0, Box::new(body?))
                    }
                    other => {
                        self.pos -= other.len_utf8();
                        self.named_group('<')?
                    }
                },
                '-' | 'i' | 'm' | 'x' => return self.option_group(ch),
                _ => return Err(Error("unsupported group kind")),
            };
            return Ok(Some(node));
        }
        if self.peek() == Some('*') {
            return Err(Error("unsupported callout"));
        }
        if self.lb_neg == Some(true) {
            return Err(Error("invalid look-behind"));
        }
        self.groups += 1;
        let group = self.groups;
        Ok(Some(Node::Capture(
            group,
            Box::new(self.alternatives(true)?),
        )))
    }

    fn named_group(&mut self, opening: char) -> Result<Node, Error> {
        if self.lb_neg == Some(true) {
            return Err(Error("invalid look-behind"));
        }
        let name = self.scan_delimited(opening)?;
        let Some(first) = name.chars().next() else {
            return Err(Error("empty group name"));
        };
        if first.is_ascii_digit() || !name.chars().all(|c| c == '_' || c.is_alphanumeric()) {
            return Err(Error("invalid group name"));
        }
        self.groups += 1;
        let group = self.groups;
        match self.names.iter_mut().find(|(k, _)| *k == name) {
            Some((_, gs)) => gs.push(group),
            None => self.names.push((name, vec![group])),
        }
        Ok(Node::Capture(group, Box::new(self.alternatives(true)?)))
    }

    fn option_group(&mut self, mut ch: char) -> Result<Option<Node>, Error> {
        let (mut opts, mut negated) = (self.options, false);
        loop {
            match ch {
                ')' => {
                    self.options = opts;
                    return Ok(None);
                }
                ':' => {
                    let saved = self.options;
                    self.options = opts;
                    let body = self.alternatives(true);
                    self.options = saved;
                    return Ok(Some(body?));
                }
                '-' => negated = true,
                'x' => opts.extend = !negated,
                'i' => opts.ignore_case = !negated,
                'm' => opts.multiline = !negated,
                _ => return Err(Error("unsupported group option")),
            }
            ch = self.next_char().ok_or(Error("end pattern in group"))?;
        }
    }

    fn scan_escape_atom(&mut self, ch: char, in_class: bool) -> Result<EscAtom, Error> {
        let neg = ch.is_ascii_uppercase();
        match ch.to_ascii_lowercase() {
            'w' => return Ok(EscAtom::Word(neg)),
            'd' => {
                return Ok(EscAtom::Set(
                    CodePointSet::from_iter(unicode::DECIMAL_NUMBER),
                    neg,
                ));
            }
            's' => {
                return Ok(EscAtom::Set(
                    CodePointSet::from_iter(unicode::WHITE_SPACE),
                    neg,
                ));
            }
            'h' => return Ok(EscAtom::Set(hex_set(), neg)),
            'p' if self.eat('{') => {
                let negated = neg ^ self.eat('^');
                return Ok(match self.property()? {
                    None => EscAtom::Word(negated),
                    Some(set) => EscAtom::Set(set, negated),
                });
            }
            _ => {}
        }
        let code = match ch {
            'o' if self.peek() == Some('{') => {
                return Err(Error("unsupported braced octal escape"));
            }
            'x' if self.pos < self.pattern.len() => {
                if self.eat('{') {
                    let (c, n) = self.scan_radix(16, 0, 8, false)?;
                    if self.peek().is_some_and(|ch| ch.is_ascii_hexdigit()) {
                        return Err(Error("too long wide char value"));
                    }
                    if n == 0 || !self.eat('}') {
                        return Err(Error("unsupported code point sequence"));
                    }
                    c
                } else {
                    let (c, _) = self.scan_radix(16, 0, 2, false)?;
                    if c >= 0x80 {
                        return Err(Error("byte escape above ASCII"));
                    }
                    c
                }
            }
            'u' if self.pos < self.pattern.len() => self.scan_radix(16, 4, 4, false)?.0,
            '0'..='7' if in_class => {
                self.pos -= 1;
                self.octal(3)?
            }
            '0' => self.octal(2)?,
            other => self.escaped_value(other)?,
        };
        Ok(EscAtom::Char(
            char::from_u32(code).ok_or(Error("invalid code point"))?,
        ))
    }

    fn octal(&mut self, max: usize) -> Result<u32, Error> {
        let (code, _) = self.scan_radix(8, 0, max, false)?;
        if code > 0xFF {
            return Err(Error("number too big"));
        }
        if code >= 0x80 {
            return Err(Error("byte escape above ASCII"));
        }
        Ok(code)
    }

    fn backref_node(&self, group: usize) -> Result<Node, Error> {
        if self.lb_neg.is_some() {
            return Err(Error("backreference in look-behind"));
        }
        if self.options.ignore_case {
            return Err(Error("ignore-case backreference"));
        }
        Ok(Node::Backref(group))
    }

    fn escape(&mut self) -> Result<(Node, bool), Error> {
        let ch = self.next_char().ok_or(Error("end pattern at escape"))?;
        match ch {
            'b' => return Ok((Node::Anchor(Anchor::WordBoundary), false)),
            'B' => return Ok((Node::Anchor(Anchor::NotWordBoundary), false)),
            'A' => return Ok((Node::Anchor(Anchor::BeginBuffer), false)),
            'G' => return Ok((Node::Anchor(Anchor::BeginPosition), false)),
            'Z' | 'z' => {
                if self.lb_neg.is_some() {
                    return Err(Error("invalid look-behind"));
                }
                return Ok((
                    Node::Anchor(if ch == 'z' {
                        Anchor::EndBuffer
                    } else {
                        Anchor::SemiEndBuffer
                    }),
                    false,
                ));
            }
            'y' | 'Y' | 'K' | 'R' | 'N' | 'O' | 'X' | 'g' => {
                return Err(Error("unsupported escape"));
            }
            '1'..='9' => {
                self.pos -= 1;
                let before = self.pos;
                if let Ok(Some(n)) = self.scan_number()
                    && n <= 1_000
                    && (n as usize <= self.groups || n <= 9)
                {
                    return Ok((self.backref_node(n as usize)?, false));
                }
                self.pos = before;
                if matches!(ch, '8' | '9') {
                    self.pos += 1;
                    return Ok((Node::Lit(ch.to_string()), true));
                }
                let c = char::from(self.octal(3)? as u8);
                return Ok((Node::Lit(c.to_string()), true));
            }
            'k' if matches!(self.peek(), Some('<' | '\'')) => {
                let opening = self.next_char().expect("delim");
                let name = self.scan_delimited(opening)?;
                if name.is_empty() {
                    return Err(Error("invalid group name"));
                }
                let group = if let Ok(n) = name.parse::<usize>() {
                    (n != 0).then_some(n).ok_or(Error("invalid backref"))?
                } else {
                    let Some((_, gs)) = self.names.iter().find(|(k, _)| *k == name) else {
                        return Err(Error("undefined name reference"));
                    };
                    if gs.len() != 1 {
                        return Err(Error("multiplex name backref"));
                    }
                    gs[0]
                };
                return Ok((self.backref_node(group)?, false));
            }
            _ => {}
        }
        Ok(match self.scan_escape_atom(ch, false)? {
            EscAtom::Char(c) => (Node::Lit(c.to_string()), true),
            EscAtom::Word(neg) => (Node::Word(neg), false),
            EscAtom::Set(set, negated) => (Node::Class(Class { set, negated }), false),
        })
    }

    fn next_escaped_code(&mut self, msg: &'static str) -> Result<u32, Error> {
        let c = self.next_char().ok_or(Error(msg))?;
        if c == '\\' {
            let e = self.next_char().ok_or(Error("end pattern at escape"))?;
            self.escaped_value(e)
        } else {
            Ok(c as u32)
        }
    }

    fn escaped_value(&mut self, ch: char) -> Result<u32, Error> {
        let ctrl = |p: &mut Self| -> Result<u32, Error> {
            if p.eat('?') {
                return Ok(0x7f);
            }
            Ok(p.next_escaped_code("end pattern at control")? & 0x9f)
        };
        Ok(match ch {
            'M' => {
                if self.next_char().ok_or(Error("end pattern at meta"))? != '-' {
                    return Err(Error("meta code syntax"));
                }
                (self.next_escaped_code("end pattern at meta")? & 0xff) | 0x80
            }
            'C' => {
                if self.next_char().ok_or(Error("end pattern at control"))? != '-' {
                    return Err(Error("control code syntax"));
                }
                ctrl(self)?
            }
            'c' => ctrl(self)?,
            'n' => 0x0a,
            't' => 0x09,
            'r' => 0x0d,
            'f' => 0x0c,
            'a' => 0x07,
            'b' => 0x08,
            'e' => 0x1b,
            'v' => 0x0b,
            other => other as u32,
        })
    }

    fn property(&mut self) -> Result<Option<CodePointSet>, Error> {
        let start = self.pos;
        loop {
            match self.next_char() {
                None | Some('(' | ')' | '{' | '|') => return Err(Error("unmatched parenthesis")),
                Some('}') => break,
                Some(_) => {}
            }
        }
        let name = &self.pattern[start..self.pos - 1];
        if !name.is_ascii() {
            return Err(Error("invalid char property name"));
        }
        let norm: String = name
            .chars()
            .filter(|c| !matches!(c, ' ' | '-' | '_'))
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let table = match norm.as_str() {
            "word" => return Ok(None),
            "l" | "letter" => unicode::LETTER,
            "lu" | "uppercaseletter" => unicode::UPPERCASE_LETTER,
            "ll" | "lowercaseletter" => unicode::LOWERCASE_LETTER,
            "lt" | "titlecaseletter" => unicode::TITLECASE_LETTER,
            "lo" | "otherletter" => unicode::OTHER_LETTER,
            "m" | "mark" | "combiningmark" => unicode::MARK,
            "n" | "number" => unicode::NUMBER,
            "nd" | "decimalnumber" | "digit" => unicode::DECIMAL_NUMBER,
            "nl" | "letternumber" => unicode::LETTER_NUMBER,
            "s" | "symbol" => unicode::SYMBOL,
            "sm" | "mathsymbol" => unicode::MATH_SYMBOL,
            "so" | "othersymbol" => unicode::OTHER_SYMBOL,
            "space" | "whitespace" => unicode::WHITE_SPACE,
            _ => return Err(Error("unsupported character property")),
        };
        Ok(Some(CodePointSet::from_iter(table)))
    }

    fn class(&mut self) -> Result<Class, Error> {
        self.enter()?;
        let negated = self.eat('^');
        let (mut set, mut prev, mut state) =
            (CodePointSet::new(), None::<CodePointSet>, ClassState::Start);
        let add_ch =
            |set: &mut CodePointSet, state: &mut ClassState, val: u32| -> Result<(), Error> {
                match *state {
                    ClassState::Value(p) => {
                        set.add(p);
                        *state = ClassState::Value(val);
                    }
                    ClassState::Range(lo) => {
                        if lo > val {
                            return Err(Error("empty range in char class"));
                        }
                        set.add_range(lo, val);
                        *state = ClassState::Complete;
                    }
                    _ => *state = ClassState::Value(val),
                }
                Ok(())
            };
        let add_set = |set: &mut CodePointSet,
                       state: &mut ClassState,
                       added: &CodePointSet|
         -> Result<(), Error> {
            if matches!(*state, ClassState::Range(_)) {
                return Err(Error("value at end of range"));
            }
            if let ClassState::Value(p) = *state {
                set.add(p);
            }
            set.union_with(added);
            *state = ClassState::Prop;
            Ok(())
        };
        if self.eat(']') {
            if !close_exists(&self.pattern[self.pos..]) {
                return Err(Error("empty char class"));
            }
            add_ch(&mut set, &mut state, ']' as u32)?;
        }
        loop {
            match self
                .next_char()
                .ok_or(Error("premature end of char class"))?
            {
                ']' => break,
                '&' if self.eat('&') => {
                    if let ClassState::Value(c) = state {
                        set.add(c);
                    }
                    state = ClassState::Start;
                    let fin = std::mem::take(&mut set);
                    prev = Some(match prev {
                        Some(p) => p.intersection(&fin),
                        None => fin,
                    });
                }
                '[' => {
                    if let Some(posix) = self.try_posix_bracket()? {
                        add_set(&mut set, &mut state, &posix)?;
                        continue;
                    }
                    if let ClassState::Value(c) = state {
                        set.add(c);
                    }
                    state = ClassState::Complete;
                    let nested = self.class()?;
                    set.union_with(&if nested.negated {
                        nested.set.complement()
                    } else {
                        nested.set
                    });
                }
                '-' => {
                    let at_end = self.pattern[self.pos..].starts_with(']')
                        || self.pattern[self.pos..].starts_with("&&");
                    match state {
                        ClassState::Value(lo) if !at_end => state = ClassState::Range(lo),
                        ClassState::Value(lo) => {
                            set.add(lo);
                            state = ClassState::Value('-' as u32);
                        }
                        ClassState::Prop if !at_end => {
                            return Err(Error("unmatched range specifier"));
                        }
                        ClassState::Range(_) => add_ch(&mut set, &mut state, '-' as u32)?,
                        _ => state = ClassState::Value('-' as u32),
                    }
                }
                '\\' => {
                    let esc = self.next_char().ok_or(Error("end pattern at escape"))?;
                    match self.scan_escape_atom(esc, true)? {
                        EscAtom::Char(c) => add_ch(&mut set, &mut state, c as u32)?,
                        EscAtom::Word(neg) => {
                            let s = CodePointSet::from_iter(unicode::WORD);
                            add_set(&mut set, &mut state, &if neg { s.complement() } else { s })?;
                        }
                        EscAtom::Set(s, neg) => {
                            add_set(&mut set, &mut state, &if neg { s.complement() } else { s })?;
                        }
                    }
                }
                other => add_ch(&mut set, &mut state, other as u32)?,
            }
        }
        if let ClassState::Value(c) = state {
            set.add(c);
        }
        if let Some(p) = prev {
            set = p.intersection(&set);
        }
        self.depth -= 1;
        Ok(Class { set, negated })
    }

    fn try_posix_bracket(&mut self) -> Result<Option<CodePointSet>, Error> {
        let Some(rest) = self.pattern[self.pos..].strip_prefix(':') else {
            return Ok(None);
        };
        let Some((body, _)) = rest.split_once(":]") else {
            return Ok(None);
        };
        let (negated, name) = body.strip_prefix('^').map_or((false, body), |s| (true, s));
        if name.is_empty() || !name.chars().all(char::is_alphabetic) {
            return Ok(None);
        }
        let set = match name {
            "ascii" => CodePointSet::from_ranges(&[(0, 0x7F)]),
            "xdigit" => hex_set(),
            "word" => CodePointSet::from_iter(unicode::WORD),
            "space" => CodePointSet::from_iter(unicode::WHITE_SPACE),
            "digit" => CodePointSet::from_iter(unicode::DECIMAL_NUMBER),
            "alnum" | "alpha" | "blank" | "cntrl" | "graph" | "lower" | "print" | "punct"
            | "upper" => return Err(Error("unsupported POSIX bracket")),
            _ => return Err(Error("invalid POSIX bracket type")),
        };
        self.pos += 3 + body.len();
        Ok(Some(if negated { set.complement() } else { set }))
    }
}

fn hex_set() -> CodePointSet {
    CodePointSet::from_ranges(&[(48, 57), (65, 70), (97, 102)])
}

fn close_exists(rest: &str) -> bool {
    let mut escaped = false;
    for ch in rest.chars() {
        if escaped {
            escaped = false;
        } else if ch == ']' {
            return true;
        } else if ch == '\\' {
            escaped = true;
        }
    }
    false
}

fn invalid_quantifier_target(node: &Node) -> bool {
    match node {
        Node::Anchor(_) | Node::LookAhead(..) | Node::LookBehind(..) => true,
        Node::Alt(bs) => bs.iter().any(invalid_quantifier_target),
        _ => false,
    }
}

const fn popular(lower: u32, upper: Option<u32>, greedy: bool) -> Option<usize> {
    match (greedy, lower, upper) {
        (true, 0, Some(1)) => Some(0),
        (true, 0, None) => Some(1),
        (true, 1, None) => Some(2),
        (false, 0, Some(1)) => Some(3),
        (false, 0, None) => Some(4),
        (false, 1, None) => Some(5),
        _ => None,
    }
}

const REDUCTION: [[u8; 6]; 6] = [
    [1, 2, 2, 5, 4, 0],
    [1, 1, 1, 6, 6, 1],
    [2, 2, 1, 0, 6, 1],
    [1, 4, 4, 1, 4, 4],
    [1, 1, 1, 1, 1, 1],
    [0, 2, 3, 4, 4, 1],
];

fn rep(lower: u32, upper: Option<u32>, greedy: bool, body: Box<Node>) -> Node {
    Node::Repeat(Repeat {
        lower,
        upper,
        greedy,
        body,
    })
}

fn assign_quantifier(spec: RepeatSpec, target: Node) -> Result<Node, Error> {
    if spec.lower == 1 && spec.upper == Some(1) {
        return Ok(target);
    }
    let Node::Repeat(mut child) = target else {
        return Ok(rep(spec.lower, spec.upper, spec.greedy, Box::new(target)));
    };
    let (p, c) = (
        popular(spec.lower, spec.upper, spec.greedy),
        popular(child.lower, child.upper, child.greedy),
    );
    if let (Some(ck), None) = (c, p) {
        let upper = if matches!(ck, 1 | 2) && spec.upper.is_some_and(|u| u > 1) && spec.greedy {
            Some(spec.lower.max(1))
        } else {
            spec.upper
        };
        return Ok(rep(
            spec.lower,
            upper,
            spec.greedy,
            Box::new(Node::Repeat(child)),
        ));
    }
    let (Some(pk), Some(ck)) = (p, c) else {
        if spec.upper == Some(spec.lower) && child.upper == Some(child.lower) {
            let n = spec
                .lower
                .checked_mul(child.lower)
                .filter(|&v| i32::try_from(v).is_ok())
                .ok_or(Error("repeat range too big"))?;
            return Ok(rep(n, Some(n), spec.greedy, child.body));
        }
        return Ok(rep(
            spec.lower,
            spec.upper,
            spec.greedy,
            Box::new(Node::Repeat(child)),
        ));
    };
    Ok(match REDUCTION[ck][pk] {
        0 => rep(
            spec.lower,
            spec.upper,
            spec.greedy,
            Box::new(Node::Repeat(child)),
        ),
        1 => Node::Repeat(child),
        2 => rep(0, None, true, child.body),
        3 => rep(1, None, true, child.body),
        4 => rep(0, None, false, child.body),
        5 => rep(0, Some(1), false, child.body),
        _ => {
            (child.lower, child.upper, child.greedy) = (1, None, true);
            rep(0, Some(1), false, Box::new(Node::Repeat(child)))
        }
    })
}
