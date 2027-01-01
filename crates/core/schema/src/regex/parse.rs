use std::collections::HashMap;
use std::ops::Range;

use super::Error;
use super::set::{CodePointSet, Interval};
use super::unicode::{self, PropertyName};

const LIMIT_MAX: usize = u16::MAX as usize;
const NESTING_DEPTH_MAX: u32 = 256;

#[derive(Clone, Copy, Debug)]
pub(super) struct Quantifier {
    pub(super) min: usize,
    pub(super) max: Option<usize>,
    pub(super) greedy: bool,
}

#[derive(Clone, Debug)]
pub(super) enum Node {
    Empty,
    Char(u32),
    CharSet(Vec<u32>),
    Bracket {
        invert: bool,
        set: CodePointSet,
    },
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
    Cat(Vec<Self>),
    Alt(Vec<Self>),
    Group {
        id: u16,
        contents: Box<Self>,
    },
    BackReference {
        group: u32,
        ignore_case: bool,
    },
    Lookaround {
        negate: bool,
        backwards: bool,
        groups: Range<u16>,
        contents: Box<Self>,
    },
    Loop {
        body: Box<Self>,
        quantifier: Quantifier,
        groups: Range<u16>,
    },
}

#[derive(Clone, Copy, Default)]
struct Flags {
    ignore_case: bool,
    multiline: bool,
    dot_all: bool,
}

enum ClassAtom {
    CodePoint(u32),
    Set(CodePointSet),
}

pub(super) struct Parsed {
    pub(super) node: Node,
    pub(super) group_count: u16,
}

pub(super) fn parse(pattern: &str) -> Result<Parsed, Error> {
    let input: Vec<char> = pattern.chars().collect();
    let mut parser = Parser {
        input: &input,
        pos: 0,
        flags: Flags::default(),
        loop_count: 0,
        group_count: 0,
        group_count_max: 0,
        named_groups: HashMap::new(),
        has_lookbehind: false,
        depth: 0,
    };
    let mut node = parser.parse_pattern()?;
    if parser.has_lookbehind {
        reverse_lookbehind_cats(&mut node, false);
    }
    Ok(Parsed {
        node,
        group_count: parser.group_count,
    })
}

fn err<T>(text: impl Into<String>) -> Result<T, Error> {
    Err(Error { text: text.into() })
}

fn wrap_nodes(mut nodes: Vec<Node>, is_alt: bool) -> Node {
    match nodes.len() {
        0 => Node::Empty,
        1 => nodes.pop().unwrap(),
        _ if is_alt => Node::Alt(nodes),
        _ => Node::Cat(nodes),
    }
}

fn reverse_lookbehind_cats(node: &mut Node, in_lb: bool) {
    match node {
        Node::Cat(nodes) => {
            if in_lb {
                nodes.reverse();
            }
            nodes
                .iter_mut()
                .for_each(|n| reverse_lookbehind_cats(n, in_lb));
        }
        Node::Alt(nodes) => nodes
            .iter_mut()
            .for_each(|n| reverse_lookbehind_cats(n, in_lb)),
        Node::Group { contents, .. } => reverse_lookbehind_cats(contents, in_lb),
        Node::Loop { body, .. } => reverse_lookbehind_cats(body, in_lb),
        Node::Lookaround {
            backwards,
            contents,
            ..
        } => reverse_lookbehind_cats(contents, *backwards),
        _ => {}
    }
}

fn builtin_class_set(ch: char) -> Option<(CodePointSet, bool)> {
    let set = match ch {
        'd' | 'D' => CodePointSet::from_intervals(&unicode::DIGITS),
        'w' | 'W' => CodePointSet::from_intervals(&unicode::WORD_CHARACTERS),
        's' | 'S' => {
            let mut s = CodePointSet::from_intervals(&unicode::WHITE_SPACE);
            s.add_set(&CodePointSet::from_intervals(&unicode::LINE_TERMINATORS));
            s
        }
        _ => return None,
    };
    Some((set, ch.is_ascii_lowercase()))
}

struct Parser<'a> {
    input: &'a [char],
    pos: usize,
    flags: Flags,
    loop_count: usize,
    group_count: u16,
    group_count_max: u32,
    named_groups: HashMap<String, Vec<u32>>,
    has_lookbehind: bool,
    depth: u32,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.input.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn try_consume(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn try_consume_str(&mut self, expected: &str) -> bool {
        let mut p = self.pos;
        for c in expected.chars() {
            if self.input.get(p) != Some(&c) {
                return false;
            }
            p += 1;
        }
        self.pos = p;
        true
    }

    fn char_node(&self, c: u32) -> Node {
        if !self.flags.ignore_case {
            return Node::Char(c);
        }
        let mut variants = unicode::unfold(c);
        if variants.len() == 1 {
            Node::Char(variants.pop().unwrap())
        } else {
            Node::CharSet(variants)
        }
    }

    fn parse_pattern(&mut self) -> Result<Node, Error> {
        self.scan_capture_groups()?;
        let body = self.parse_disjunction()?;
        match self.peek() {
            Some(')') => err("Unbalanced parenthesis"),
            Some(c) => err(format!("Unexpected char: {c}")),
            None => Ok(body),
        }
    }

    fn parse_disjunction(&mut self) -> Result<Node, Error> {
        self.depth += 1;
        if self.depth > NESTING_DEPTH_MAX {
            return err("Regular expression is too deeply nested");
        }
        let mut terms = vec![self.parse_term()?];
        while self.try_consume('|') {
            terms.push(self.parse_term()?);
        }
        self.depth -= 1;
        Ok(wrap_nodes(terms, true))
    }

    fn parse_term(&mut self) -> Result<Node, Error> {
        let mut result = Vec::new();
        while let Some(c) = self.peek() {
            if matches!(c, ')' | '|') {
                break;
            }
            let start_group = self.group_count;
            let quant_ok = self.parse_atom(c, &mut result)?;
            let Some(quantifier) = self.try_consume_quantifier()? else {
                continue;
            };
            if !quant_ok {
                return err("Quantifier not allowed here");
            }
            if quantifier.max.is_some_and(|max| quantifier.min > max) {
                return err("Invalid quantifier");
            }
            if self.loop_count >= LIMIT_MAX {
                return err("Loop count limit exceeded");
            }
            self.loop_count += 1;
            let body = Box::new(result.pop().unwrap());
            result.push(Node::Loop {
                body,
                quantifier,
                groups: start_group..self.group_count,
            });
        }
        Ok(wrap_nodes(result, false))
    }

    fn parse_atom(&mut self, c: char, result: &mut Vec<Node>) -> Result<bool, Error> {
        match c {
            '^' | '$' => {
                self.pos += 1;
                result.push(Node::Anchor {
                    end: c == '$',
                    multiline: self.flags.multiline,
                });
                Ok(false)
            }
            '\\' => {
                self.pos += 1;
                let Some(esc) = self.peek() else {
                    return err("Incomplete escape");
                };
                if matches!(esc, 'b' | 'B') {
                    self.pos += 1;
                    result.push(Node::WordBoundary {
                        invert: esc == 'B',
                        ignore_case: self.flags.ignore_case,
                    });
                } else {
                    result.push(self.parse_atom_escape(esc)?);
                }
                Ok(true)
            }
            '.' => {
                self.pos += 1;
                result.push(Node::Any {
                    dot_all: self.flags.dot_all,
                });
                Ok(true)
            }
            '(' => self.parse_group(result),
            '[' => {
                result.push(self.parse_bracket()?);
                Ok(true)
            }
            '*' | '+' | '?' | ']' | '{' | '}' => err("Invalid atom character"),
            _ => {
                self.pos += 1;
                result.push(self.char_node(u32::from(c)));
                Ok(true)
            }
        }
    }

    fn parse_group(&mut self, result: &mut Vec<Node>) -> Result<bool, Error> {
        let mut quant_ok = true;
        let lookarounds = [
            ("(?=", false, false),
            ("(?!", true, false),
            ("(?<=", false, true),
            ("(?<!", true, true),
        ];
        if let Some(&(_, negate, backwards)) =
            lookarounds.iter().find(|(p, _, _)| self.try_consume_str(p))
        {
            quant_ok = false;
            self.has_lookbehind |= backwards;
            let start_group = self.group_count;
            let contents = Box::new(self.parse_disjunction()?);
            result.push(Node::Lookaround {
                negate,
                backwards,
                groups: start_group..self.group_count,
                contents,
            });
        } else if self.try_consume_str("(?:") {
            result.push(self.parse_disjunction()?);
        } else if let Some(group) = self.try_parse_modifier_group()? {
            result.push(group);
        } else {
            self.pos += 1;
            let id = self.group_count;
            if usize::from(id) >= LIMIT_MAX {
                return err("Capture group count limit exceeded");
            }
            self.group_count += 1;
            if self.try_consume('?') && self.try_parse_group_name().is_none() {
                return err("Invalid token at named capture group identifier");
            }
            let contents = Box::new(self.parse_disjunction()?);
            result.push(Node::Group { id, contents });
        }
        if !self.try_consume(')') {
            return err("Unbalanced parenthesis");
        }
        Ok(quant_ok)
    }

    fn try_parse_modifier_group(&mut self) -> Result<Option<Node>, Error> {
        let mut cursor = self.pos;
        if self.input.get(cursor) != Some(&'(') || self.input.get(cursor + 1) != Some(&'?') {
            return Ok(None);
        }
        cursor += 2;
        if matches!(self.input.get(cursor), None | Some('<')) {
            return Ok(None);
        }
        let (mut seen_hyphen, mut saw_flag) = (false, false);
        let mut overrides = [None; 3];
        while let Some(&ch) = self.input.get(cursor) {
            match ch {
                'i' | 'm' | 's' => {
                    let slot = match ch {
                        'i' => 0,
                        'm' => 1,
                        _ => 2,
                    };
                    if overrides[slot].is_some() {
                        return err("Invalid group modifier");
                    }
                    overrides[slot] = Some(!seen_hyphen);
                    saw_flag = true;
                }
                '-' if !seen_hyphen => seen_hyphen = true,
                ':' if saw_flag => {
                    self.pos = cursor + 1;
                    let saved = self.flags;
                    if let Some(v) = overrides[0] {
                        self.flags.ignore_case = v;
                    }
                    if let Some(v) = overrides[1] {
                        self.flags.multiline = v;
                    }
                    if let Some(v) = overrides[2] {
                        self.flags.dot_all = v;
                    }
                    let contents = self.parse_disjunction();
                    self.flags = saved;
                    return contents.map(Some);
                }
                _ => return err("Invalid group modifier"),
            }
            cursor += 1;
        }
        err("Invalid group modifier")
    }

    fn parse_bracket(&mut self) -> Result<Node, Error> {
        self.pos += 1;
        let invert = self.try_consume('^');
        let mut set = CodePointSet::new();
        loop {
            match self.peek() {
                None => return err("Unbalanced bracket"),
                Some(']') => {
                    self.pos += 1;
                    if self.flags.ignore_case {
                        set = unicode::add_case_variants(&set);
                    }
                    return Ok(Node::Bracket { invert, set });
                }
                Some(_) => {}
            }
            let Some(first) = self.try_parse_class_atom()? else {
                continue;
            };
            if !self.try_consume('-') {
                add_class_atom(&mut set, first);
                continue;
            }
            let Some(second) = self.try_parse_class_atom()? else {
                add_class_atom(&mut set, first);
                set.add_one(u32::from('-'));
                continue;
            };
            let (ClassAtom::CodePoint(low), ClassAtom::CodePoint(high)) = (first, second) else {
                return err("Invalid character range");
            };
            if low > high {
                return err(
                    "Range values reversed, start char code is greater than end char code.",
                );
            }
            set.add(Interval::new(low, high));
        }
    }

    fn try_parse_class_atom(&mut self) -> Result<Option<ClassAtom>, Error> {
        match self.peek() {
            None | Some(']') => Ok(None),
            Some('\\') => {
                self.pos += 1;
                let Some(esc) = self.peek() else {
                    return err("Unterminated escape");
                };
                match esc {
                    'b' => {
                        self.pos += 1;
                        Ok(Some(ClassAtom::CodePoint(0x08)))
                    }
                    '-' => {
                        self.pos += 1;
                        Ok(Some(ClassAtom::CodePoint(u32::from('-'))))
                    }
                    'p' | 'P' => {
                        self.pos += 1;
                        let s = self.parse_property_escape()?;
                        Ok(Some(ClassAtom::Set(if esc == 'P' {
                            s.inverted()
                        } else {
                            s
                        })))
                    }
                    _ if builtin_class_set(esc).is_some() => {
                        self.pos += 1;
                        let (s, pos) = builtin_class_set(esc).unwrap();
                        Ok(Some(ClassAtom::Set(if pos { s } else { s.inverted() })))
                    }
                    _ => Ok(Some(ClassAtom::CodePoint(self.parse_character_escape()?))),
                }
            }
            Some(c) => {
                self.pos += 1;
                Ok(Some(ClassAtom::CodePoint(u32::from(c))))
            }
        }
    }

    fn try_consume_quantifier(&mut self) -> Result<Option<Quantifier>, Error> {
        let (min, max) = match self.peek() {
            Some('+') => {
                self.pos += 1;
                (1, None)
            }
            Some('*') => {
                self.pos += 1;
                (0, None)
            }
            Some('?') => {
                self.pos += 1;
                (0, Some(1))
            }
            Some('{') => {
                let start = self.pos;
                self.pos += 1;
                let Some(min) = self.try_consume_decimal() else {
                    self.pos = start;
                    return err("Invalid quantifier");
                };
                let max = if self.try_consume(',') {
                    self.try_consume_decimal()
                } else {
                    Some(min)
                };
                if !self.try_consume('}') {
                    self.pos = start;
                    return err("Invalid quantifier");
                }
                (min, max)
            }
            _ => return Ok(None),
        };
        Ok(Some(Quantifier {
            min,
            max,
            greedy: !self.try_consume('?'),
        }))
    }

    fn try_consume_decimal(&mut self) -> Option<usize> {
        let mut value = 0usize;
        let mut any = false;
        while let Some(d) = self.peek().and_then(|c| c.to_digit(10)) {
            self.pos += 1;
            any = true;
            value = value.saturating_mul(10).saturating_add(d as usize);
        }
        any.then_some(value)
    }

    fn parse_atom_escape(&mut self, c: char) -> Result<Node, Error> {
        if let Some((mut set, positive)) = builtin_class_set(c) {
            self.pos += 1;
            if self.flags.ignore_case {
                set = unicode::add_case_variants(&set);
            }
            if !positive {
                set = set.inverted();
            }
            return Ok(Node::Bracket { invert: false, set });
        }
        match c {
            'p' | 'P' => {
                self.pos += 1;
                let set = self.parse_property_escape()?;
                let negate = c == 'P';
                if !self.flags.ignore_case {
                    Ok(Node::Bracket {
                        invert: negate,
                        set,
                    })
                } else {
                    let s = if negate { set.inverted() } else { set };
                    Ok(Node::Bracket {
                        invert: false,
                        set: unicode::add_case_variants(&s),
                    })
                }
            }
            '1'..='9' => {
                let group = self.try_consume_decimal().unwrap();
                if group > self.group_count_max as usize {
                    return err("Invalid character escape");
                }
                Ok(Node::BackReference {
                    group: group as u32,
                    ignore_case: self.flags.ignore_case,
                })
            }
            'k' => {
                self.pos += 1;
                let Some(name) = self.try_parse_group_name() else {
                    return err("Invalid named backreference syntax");
                };
                let Some(indices) = self.named_groups.get(&name) else {
                    return err(format!(
                        "Backreference to invalid named capture group: {name}"
                    ));
                };
                let ignore_case = self.flags.ignore_case;
                let refs = indices
                    .iter()
                    .map(|i| Node::BackReference {
                        group: i + 1,
                        ignore_case,
                    })
                    .collect();
                Ok(wrap_nodes(refs, true))
            }
            _ => {
                let ch = self.parse_character_escape()?;
                Ok(self.char_node(ch))
            }
        }
    }

    fn parse_property_escape(&mut self) -> Result<CodePointSet, Error> {
        if !self.try_consume('{') {
            return err("Invalid character at property escape start");
        }
        let mut buf = String::new();
        let mut name: Option<PropertyName> = None;
        while let Some(c) = self.peek() {
            match c {
                '}' => {
                    self.pos += 1;
                    return unicode::property(&buf, name).ok_or_else(|| Error {
                        text: "Invalid property name".into(),
                    });
                }
                '=' if name.is_none() => {
                    self.pos += 1;
                    let Some(prop) = unicode::property_name(&buf) else {
                        break;
                    };
                    name = Some(prop);
                    buf.clear();
                }
                c if c.is_ascii_alphanumeric() || c == '_' => {
                    self.pos += 1;
                    buf.push(c);
                }
                _ => break,
            }
        }
        err("Invalid property name")
    }

    fn parse_character_escape(&mut self) -> Result<u32, Error> {
        match self.next().unwrap() {
            'f' => Ok(0x0C),
            'n' => Ok(0x0A),
            'r' => Ok(0x0D),
            't' => Ok(0x09),
            'v' => Ok(0x0B),
            'c' => match self.next() {
                Some(l) if l.is_ascii_alphabetic() => Ok(u32::from(l) % 32),
                _ => err("Invalid character escape"),
            },
            '0' if !self.peek().is_some_and(|n| n.is_ascii_digit()) => Ok(0),
            'x' => match (
                self.next().and_then(|d| d.to_digit(16)),
                self.next().and_then(|d| d.to_digit(16)),
            ) {
                (Some(h), Some(l)) => Ok(h * 16 + l),
                _ => err("Invalid character escape"),
            },
            'u' => self.try_parse_unicode_escape().ok_or_else(|| Error {
                text: "Invalid unicode escape".into(),
            }),
            c if matches!(
                c,
                '^' | '$'
                    | '\\'
                    | '.'
                    | '*'
                    | '+'
                    | '?'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '|'
                    | '/'
            ) =>
            {
                Ok(u32::from(c))
            }
            _ => err("Invalid character escape"),
        }
    }

    fn try_parse_unicode_escape(&mut self) -> Option<u32> {
        let start = self.pos;
        if self.try_consume('{') {
            let mut digits = String::new();
            while let Some(c) = self.next() {
                if c == '}' {
                    return u32::from_str_radix(&digits, 16)
                        .ok()
                        .filter(|&cp| cp <= super::set::CODE_POINT_MAX)
                        .or_else(|| {
                            self.pos = start;
                            None
                        });
                }
                digits.push(c);
            }
            self.pos = start;
            return None;
        }
        let Some(unit) = self.try_parse_hex4() else {
            self.pos = start;
            return None;
        };
        if !(0xD800..=0xDBFF).contains(&unit) || !self.try_consume_str("\\u") {
            return Some(u32::from(unit));
        }
        let after = self.pos;
        self.try_parse_hex4()
            .and_then(|low| char::decode_utf16([unit, low]).next()?.ok())
            .map(u32::from)
            .or_else(|| {
                self.pos = after;
                Some(u32::from(unit))
            })
    }

    fn try_parse_hex4(&mut self) -> Option<u16> {
        let mut digits = String::with_capacity(4);
        for _ in 0..4 {
            digits.push(self.next()?);
        }
        u16::from_str_radix(&digits, 16).ok()
    }

    fn try_parse_group_name(&mut self) -> Option<String> {
        if !self.try_consume('<') {
            return None;
        }
        let start = self.pos;
        let next_ch = |p: &mut Self| -> Option<char> {
            let c = p.next()?;
            if c == '\\' && p.try_consume('u') {
                p.try_parse_unicode_escape().and_then(char::from_u32)
            } else {
                Some(c)
            }
        };
        let parsed = (|| {
            let first = next_ch(self)?;
            if !(unicode::is_identifier_start(u32::from(first)) || matches!(first, '$' | '_')) {
                return None;
            }
            let mut name = String::from(first);
            loop {
                let c = next_ch(self)?;
                if c == '>' {
                    return Some(name);
                }
                if !(unicode::is_identifier_continue(u32::from(c))
                    || matches!(c, '$' | '_' | '\u{200C}' | '\u{200D}'))
                {
                    return None;
                }
                name.push(c);
            }
        })();
        if parsed.is_none() {
            self.pos = start;
        }
        parsed
    }

    fn scan_capture_groups(&mut self) -> Result<(), Error> {
        let start = self.pos;
        let mut depth = 0usize;
        let mut alts = HashMap::from([(0usize, 0usize)]);
        let mut locs: HashMap<String, Vec<Vec<(usize, usize)>>> = HashMap::new();
        while let Some(c) = self.next() {
            match c {
                '\\' => {
                    self.next();
                }
                '[' => {
                    while let Some(bc) = self.next() {
                        if bc == '\\' {
                            self.next();
                        } else if bc == ']' {
                            break;
                        }
                    }
                }
                '(' => {
                    let (capturing, name) = if self.try_consume('?') {
                        let n = self.try_parse_group_name();
                        (n.is_some(), n)
                    } else {
                        (true, None)
                    };
                    if let Some(name) = name {
                        let path = (0..=depth)
                            .map(|l| (l, alts.get(&l).copied().unwrap_or(0)))
                            .collect();
                        locs.entry(name.clone()).or_default().push(path);
                        self.named_groups
                            .entry(name)
                            .or_default()
                            .push(self.group_count_max);
                    }
                    if capturing && (self.group_count_max as usize) < LIMIT_MAX {
                        self.group_count_max += 1;
                    }
                    depth += 1;
                    alts.insert(depth, 0);
                }
                ')' if depth > 0 => {
                    alts.remove(&depth);
                    depth -= 1;
                }
                '|' => *alts.entry(depth).or_insert(0) += 1,
                _ => {}
            }
        }
        self.pos = start;
        let conflict = locs.values().any(|paths| {
            paths.iter().enumerate().any(|(i, p)| {
                paths[i + 1..].iter().any(|o| {
                    let n = p.len().min(o.len());
                    p[..n] == o[..n]
                })
            })
        });
        if conflict {
            return err("Duplicate capture group name");
        }
        Ok(())
    }
}

fn add_class_atom(set: &mut CodePointSet, atom: ClassAtom) {
    match atom {
        ClassAtom::CodePoint(c) => set.add_one(c),
        ClassAtom::Set(s) => set.add_set(&s),
    }
}
