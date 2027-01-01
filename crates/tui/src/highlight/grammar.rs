use super::{regex::Regex, syntaxes};
use std::{marker::PhantomData, ops::Deref, sync::OnceLock};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) struct Scope(u128);

impl Scope {
    pub(super) const fn new(a: u64, b: u64) -> Self {
        Self(((a as u128) << 64) | (b as u128))
    }

    pub(super) fn parse(text: &str) -> Self {
        let mut bits = 0_u128;
        for (i, atom) in text.trim_end_matches('.').split('.').enumerate() {
            assert!(i < 8, "a scope has at most eight atoms");
            let n = syntaxes::atoms().binary_search(&atom).expect("scope atom") as u128 + 1;
            bits |= n << ((7 - i) * 16);
        }
        Self(bits)
    }

    pub(super) const fn len(self) -> u32 {
        8 - self.0.trailing_zeros() / 16
    }

    pub(super) const fn is_prefix_of(self, other: Self) -> bool {
        let missing = self.0.trailing_zeros() / 16;
        let mask = if missing == 8 {
            0
        } else {
            u128::MAX << (missing * 16)
        };
        (self.0 ^ other.0) & mask == 0
    }
}

pub(super) trait Pooled: Sized + 'static {
    fn pool() -> &'static [Self];
}
impl Pooled for u16 {
    fn pool() -> &'static [Self] {
        syntaxes::scope_lists()
    }
}
impl Pooled for u32 {
    fn pool() -> &'static [Self] {
        syntaxes::context_lists()
    }
}
impl Pooled for Pattern {
    fn pool() -> &'static [Self] {
        syntaxes::pattern_lists()
    }
}
impl Pooled for (usize, List<u16>) {
    fn pool() -> &'static [Self] {
        syntaxes::capture_lists()
    }
}
impl Pooled for &'static str {
    fn pool() -> &'static [Self] {
        syntaxes::extension_lists()
    }
}

#[derive(Clone, Copy)]
pub(super) struct List<T>(u32, u32, PhantomData<T>);

impl<T> List<T> {
    pub(super) const EMPTY: Self = Self::new(0, 0);
    pub(super) const fn new(start: u32, len: u32) -> Self {
        Self(start, len, PhantomData)
    }
}

impl<T: Pooled> Deref for List<T> {
    type Target = [T];
    fn deref(&self) -> &'static [T] {
        &T::pool()[self.0 as usize..(self.0 + self.1) as usize]
    }
}

pub(super) fn scope(i: u16) -> Scope {
    syntaxes::scopes()[usize::from(i)]
}
pub(super) fn context(i: u32) -> &'static Context {
    &syntaxes::contexts()[i as usize]
}
pub(super) fn match_pattern(i: u32) -> &'static MatchPattern {
    &syntaxes::matches()[i as usize]
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ClearAmount {
    TopN(u32),
    All,
}

#[derive(Clone, Copy)]
pub(super) enum Pattern {
    Match(u32),
    Include(u32),
}

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Push(List<u32>),
    Set(List<u32>),
    Pop,
    None,
}

pub(super) struct MatchPattern {
    pub(super) has_captures: bool,
    pub(super) regex: u32,
    pub(super) scope: List<u16>,
    pub(super) captures: List<(usize, List<u16>)>,
    pub(super) operation: Operation,
    pub(super) with_prototype: Option<u32>,
}

pub(super) struct Context {
    pub(super) meta_scope: List<u16>,
    pub(super) meta_content_scope: List<u16>,
    pub(super) clear_scopes: Option<ClearAmount>,
    pub(super) prototype: Option<u32>,
    pub(super) uses_backrefs: bool,
    pub(super) patterns: List<Pattern>,
}

pub struct Syntax {
    pub name: &'static str,
    pub(super) file_extensions: List<&'static str>,
    pub(super) start: u32,
}

pub struct SyntaxSet {
    regexes: Box<[OnceLock<Regex>]>,
    patterns: Box<[OnceLock<Box<[u32]>>]>,
}

impl SyntaxSet {
    pub(super) fn load() -> Self {
        Self {
            regexes: (0..syntaxes::regexes().len())
                .map(|_| OnceLock::new())
                .collect(),
            patterns: (0..syntaxes::contexts().len())
                .map(|_| OnceLock::new())
                .collect(),
        }
    }

    pub fn find_syntax_by_name(&self, name: &str) -> Option<&'static Syntax> {
        syntaxes::syntaxes().iter().rev().find(|s| s.name == name)
    }

    pub fn find_syntax_by_extension(&self, ext: &str) -> Option<&'static Syntax> {
        syntaxes::syntaxes().iter().rev().find(|s| {
            s.file_extensions
                .iter()
                .any(|k| k.eq_ignore_ascii_case(ext))
        })
    }

    pub fn find_syntax_by_token(&self, token: &str) -> Option<&'static Syntax> {
        self.find_syntax_by_extension(token).or_else(|| {
            syntaxes::syntaxes()
                .iter()
                .rev()
                .find(|s| s.name.eq_ignore_ascii_case(token))
        })
    }

    pub fn find_syntax_plain_text(&self) -> &'static Syntax {
        self.find_syntax_by_name("Plain Text").expect("plain text")
    }

    pub(super) fn regex(&self, index: u32) -> &Regex {
        self.regexes[index as usize]
            .get_or_init(|| Regex::new(syntaxes::regexes()[index as usize]).expect("syntax regex"))
    }

    pub(super) fn patterns(&self, context: u32) -> &[u32] {
        self.patterns[context as usize].get_or_init(|| {
            let contexts = syntaxes::contexts();
            let (mut matches, mut stack) = (Vec::new(), vec![(context, 0_usize)]);
            while let Some(top) = stack.last_mut() {
                let Some(&pat) = contexts[top.0 as usize].patterns.get(top.1) else {
                    stack.pop();
                    continue;
                };
                top.1 += 1;
                match pat {
                    Pattern::Match(i) => matches.push(i),
                    Pattern::Include(inc) => {
                        assert!(stack.len() < contexts.len(), "cyclic syntax include");
                        stack.push((inc, 0));
                    }
                }
            }
            matches.into_boxed_slice()
        })
    }
}
