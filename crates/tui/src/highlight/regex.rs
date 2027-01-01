mod engine;
mod parse;
mod unicode;

use std::{fmt, sync::OnceLock};

pub(crate) use engine::Searcher;

pub(super) const CODE_POINT_MAX: u32 = 0x10_FFFF;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error(pub(super) &'static str);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid regular expression: {}", self.0)
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchError {
    RetryLimitInMatch,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CodePointSet(Vec<(u32, u32)>);

impl CodePointSet {
    pub(super) const fn new() -> Self {
        Self(Vec::new())
    }

    pub(super) fn from_ranges(ranges: &[(u32, u32)]) -> Self {
        ranges.iter().copied().collect()
    }

    pub(super) fn ranges(&self) -> &[(u32, u32)] {
        &self.0
    }

    fn normalize(&mut self) {
        self.0.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(self.0.len());
        for &(lo, hi) in &self.0 {
            match merged.last_mut() {
                Some(p) if lo <= p.1.saturating_add(1) => p.1 = p.1.max(hi),
                _ => merged.push((lo, hi)),
            }
        }
        self.0 = merged;
    }

    pub(super) fn contains(&self, code: u32) -> bool {
        let i = self.0.partition_point(|&(_, hi)| hi < code);
        i < self.0.len() && self.0[i].0 <= code
    }

    pub(super) fn add_range(&mut self, lo: u32, hi: u32) {
        let start = self
            .0
            .partition_point(|&(_, end)| end.saturating_add(1) < lo);
        let (mut a, mut b, mut end) = (lo, hi, start);
        while end < self.0.len() && self.0[end].0 <= hi.saturating_add(1) {
            (a, b, end) = (a.min(self.0[end].0), b.max(self.0[end].1), end + 1);
        }
        self.0.splice(start..end, [(a, b)]);
    }

    pub(super) fn add(&mut self, code: u32) {
        self.add_range(code, code);
    }

    pub(super) fn union_with(&mut self, other: &Self) {
        self.0.extend_from_slice(&other.0);
        self.normalize();
    }

    pub(super) fn intersection(&self, other: &Self) -> Self {
        let (mut out, mut i, mut j) = (Vec::new(), 0, 0);
        while i < self.0.len() && j < other.0.len() {
            let ((a0, a1), (b0, b1)) = (self.0[i], other.0[j]);
            if a0.max(b0) <= a1.min(b1) {
                out.push((a0.max(b0), a1.min(b1)));
            }
            if a1 < b1 {
                i += 1;
            } else {
                j += 1;
            }
        }
        Self(out)
    }

    pub(super) fn complement(&self) -> Self {
        let (mut out, mut next) = (Vec::new(), 0_u32);
        for &(lo, hi) in &self.0 {
            if lo > next {
                out.push((next, lo - 1));
            }
            next = hi.saturating_add(1);
        }
        if next <= CODE_POINT_MAX && self.0.last().is_none_or(|&(_, hi)| hi < CODE_POINT_MAX) {
            out.push((next, CODE_POINT_MAX));
        }
        Self(out)
    }
}

impl FromIterator<(u32, u32)> for CodePointSet {
    fn from_iter<I: IntoIterator<Item = (u32, u32)>>(iter: I) -> Self {
        let mut set = Self(iter.into_iter().collect());
        set.normalize();
        set
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Anchor {
    BeginLine,
    EndLine,
    BeginBuffer,
    EndBuffer,
    SemiEndBuffer,
    BeginPosition,
    WordBoundary,
    NotWordBoundary,
}

#[derive(Clone, Debug)]
struct Class {
    set: CodePointSet,
    negated: bool,
}

#[derive(Clone, Debug)]
struct Repeat {
    lower: u32,
    upper: Option<u32>,
    greedy: bool,
    body: Box<Node>,
}

#[derive(Clone, Debug)]
enum Node {
    Empty,
    Fail,
    Lit(String),
    Class(Class),
    Word(bool),
    Any(bool),
    Anchor(Anchor),
    LookAhead(bool, Box<Self>),
    LookBehind(bool, u32, Box<Self>),
    Backref(usize),
    Capture(usize, Box<Self>),
    Atomic(Box<Self>),
    Repeat(Repeat),
    Concat(Vec<Self>),
    Alt(Vec<Self>),
}

type FoldKey = (u8, [u32; 3]);

fn fold_key(codes: &[u32]) -> FoldKey {
    let mut buf = [0_u32; 3];
    buf[..codes.len()].copy_from_slice(codes);
    (codes.len() as u8, buf)
}

fn fold_table() -> &'static [(FoldKey, Vec<u32>)] {
    static TABLE: OnceLock<Vec<(FoldKey, Vec<u32>)>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut pairs: Vec<_> = unicode::case_foldings()
            .map(|(u, f)| (fold_key(f.as_slice()), u))
            .collect();
        pairs.sort_unstable();
        let mut groups: Vec<(FoldKey, Vec<u32>)> = Vec::new();
        for (key, unfold) in pairs {
            match groups.last_mut() {
                Some((k, v)) if *k == key => v.push(unfold),
                _ => groups.push((key, vec![unfold])),
            }
        }
        groups
    })
}

fn find_fold(codes: &[u32]) -> Option<&'static [u32]> {
    let table = fold_table();
    table
        .binary_search_by_key(&fold_key(codes), |g| g.0)
        .ok()
        .map(|i| table[i].1.as_slice())
}

fn cartesian(codes: &[u32], skip: Option<&[u32]>) -> Vec<Vec<u32>> {
    let mut out = vec![Vec::new()];
    for &code in codes {
        let mut opts = vec![code];
        opts.extend_from_slice(find_fold(&[code]).unwrap_or_default());
        out = out
            .iter()
            .flat_map(|p| opts.iter().map(move |&o| [p.as_slice(), &[o]].concat()))
            .collect();
    }
    if let Some(skip) = skip {
        out.retain(|v| v.as_slice() != skip);
    }
    out
}

fn fold_items(pat: &[u32]) -> Vec<(usize, Vec<u32>)> {
    let simple = |c| match unicode::case_fold(c) {
        Some(unicode::Fold::One([f])) => f,
        _ => c,
    };
    for len in [3, 2] {
        if pat.len() >= len {
            let key: Vec<u32> = pat[..len].iter().map(|&c| simple(c)).collect();
            if let Some(unfolds) = find_fold(&key) {
                return unfolds
                    .iter()
                    .map(|&u| (len, vec![u]))
                    .chain(
                        cartesian(&key, Some(&pat[..len]))
                            .into_iter()
                            .map(|v| (len, v)),
                    )
                    .collect();
            }
        }
    }
    let mut items = Vec::new();
    match unicode::case_fold(pat[0]) {
        Some(fold) => {
            let f = fold.as_slice();
            if f.len() == 1 {
                items.push((1, vec![f[0]]));
            }
            items.extend(
                find_fold(f)
                    .unwrap_or_default()
                    .iter()
                    .filter(|&&u| u != pat[0])
                    .map(|&u| (1, vec![u])),
            );
            if f.len() > 1 {
                items.extend(cartesian(f, None).into_iter().map(|v| (1, v)));
            }
        }
        None => items.extend(
            find_fold(&[pat[0]])
                .unwrap_or_default()
                .iter()
                .map(|&u| (1, vec![u])),
        ),
    }
    items
}

fn code_string(codes: &[u32]) -> String {
    codes
        .iter()
        .map(|&c| char::from_u32(c).expect("scalar"))
        .collect()
}

fn class_of(codes: impl IntoIterator<Item = u32>) -> Node {
    Node::Class(Class {
        set: codes.into_iter().map(|c| (c, c)).collect(),
        negated: false,
    })
}

fn push_lit(list: &mut Vec<Node>, s: &str) {
    if let Some(Node::Lit(prev)) = list.last_mut() {
        prev.push_str(s);
    } else {
        list.push(Node::Lit(s.to_owned()));
    }
}

fn unravel_ignore_case(text: &str, in_lb: bool) -> Result<Node, Error> {
    let pat: Vec<u32> = text.chars().map(u32::from).collect();
    let (mut list, mut pos) = (Vec::<Node>::new(), 0);
    while pos < pat.len() {
        let mut items = fold_items(&pat[pos..]);
        if in_lb {
            if items.first().is_some_and(|(c, _)| *c != 1) {
                items = fold_items(&pat[pos..pos + 1]);
            }
            items.retain(|(c, v)| *c == 1 && v.len() == 1);
        }
        if items.is_empty() {
            push_lit(&mut list, &code_string(&pat[pos..pos + 1]));
            pos += 1;
            continue;
        }
        let consumed = items[0].0;
        if items.iter().any(|(c, _)| *c != consumed) {
            return Err(Error("case folding items of different lengths"));
        }
        let next = pos + consumed;
        if consumed == 1 && items.iter().all(|(_, v)| v.len() == 1) {
            list.push(class_of(
                std::iter::once(pat[pos]).chain(items.iter().map(|(_, v)| v[0])),
            ));
        } else {
            let branches = std::iter::once(Node::Lit(code_string(&pat[pos..next])))
                .chain(items.iter().map(|(_, v)| Node::Lit(code_string(v))))
                .collect();
            list.push(Node::Alt(branches));
        }
        pos = next;
    }
    Ok(if list.len() == 1 {
        list.pop().expect("one")
    } else {
        Node::Concat(list)
    })
}

fn fold_class(class: Class) -> Node {
    let Class { mut set, negated } = class;
    let mut branches = Vec::new();
    for &((len, buf), ref unfolds) in fold_table() {
        let fold = &buf[..usize::from(len)];
        if !(unfolds.iter().any(|&c| set.contains(c)) || (len == 1 && set.contains(fold[0]))) {
            continue;
        }
        if len > 1 && !negated {
            let mut nodes = Vec::new();
            for &code in fold {
                match find_fold(&[code]) {
                    Some(u) => nodes.push(class_of(u.iter().copied().chain(std::iter::once(code)))),
                    None => push_lit(&mut nodes, &code_string(&[code])),
                }
            }
            branches.push(if nodes.len() == 1 {
                nodes.pop().expect("one")
            } else {
                Node::Concat(nodes)
            });
        }
        for &c in unfolds {
            set.add(c);
        }
        if len == 1 {
            set.add(fold[0]);
        }
    }
    let node = Node::Class(Class { set, negated });
    if branches.is_empty() {
        node
    } else {
        branches.insert(0, node);
        Node::Alt(branches)
    }
}

pub(crate) struct Regex {
    program: engine::Program,
}

impl Regex {
    pub(crate) fn new(pattern: &str) -> Result<Self, Error> {
        let (root, groups) = parse::parse(pattern)?;
        Ok(Self {
            program: engine::compile(root, groups)?,
        })
    }

    pub(crate) fn search(
        &self,
        text: &str,
        start: usize,
        region: &mut Region,
        searcher: &mut Searcher,
    ) -> Result<bool, SearchError> {
        assert!(start <= text.len() && text.is_char_boundary(start));
        searcher.search(&self.program, text, start, region)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Region {
    positions: Vec<Option<(usize, usize)>>,
}

impl Region {
    pub(crate) fn pos(&self, index: usize) -> Option<(usize, usize)> {
        self.positions.get(index).copied().flatten()
    }
}
