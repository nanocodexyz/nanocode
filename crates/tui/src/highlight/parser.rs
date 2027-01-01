use super::{
    grammar::{self, ClearAmount, Context, MatchPattern, Operation, Scope, Syntax, SyntaxSet},
    regex::{self, Regex, Region, Searcher},
};
use std::{
    collections::HashMap,
    hash::{BuildHasherDefault, Hasher},
};

const PUSH_DEPTH_MAX: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScopeStackOp {
    Push(Scope),
    Pop(usize),
    Clear(ClearAmount),
    Restore,
    Noop,
}

#[derive(Debug)]
pub enum ParseError {
    MissingMainContext,
    Regex(regex::Error),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingMainContext => {
                write!(f, "the main syntax context was popped from the stack")
            }
            Self::Regex(e) => write!(
                f,
                "a syntax regular expression with captured text failed: {e}"
            ),
        }
    }
}

impl std::error::Error for ParseError {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StateLevel {
    context: u32,
    prototypes: Vec<u32>,
    captures: Option<(Region, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseState {
    stack: Vec<StateLevel>,
    first_line: bool,
    proto_starts: Vec<usize>,
}

#[derive(Default)]
struct PatternHasher(u64);

impl Hasher for PatternHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_u32(&mut self, v: u32) {
        self.0 = u64::from(v).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

struct Line<'a> {
    text: &'a str,
    syntaxes: &'a SyntaxSet,
    cache: HashMap<u32, Option<Region>, BuildHasherDefault<PatternHasher>>,
    scratch: Region,
    searcher: Searcher,
}

impl ParseState {
    pub fn new(syntax: &Syntax) -> Self {
        Self {
            stack: vec![StateLevel {
                context: syntax.start,
                prototypes: Vec::new(),
                captures: None,
            }],
            first_line: true,
            proto_starts: Vec::new(),
        }
    }

    pub(super) fn parse_line(
        &mut self,
        text: &str,
        syntaxes: &SyntaxSet,
    ) -> Result<Vec<(usize, ScopeStackOp)>, ParseError> {
        let level = self.stack.last().ok_or(ParseError::MissingMainContext)?;
        let mut ops = Vec::new();
        if self.first_line {
            if let Some(&s) = grammar::context(level.context).meta_content_scope.first() {
                ops.push((0, ScopeStackOp::Push(grammar::scope(s))));
            }
            self.first_line = false;
        }
        let mut line = Line {
            text,
            syntaxes,
            cache: HashMap::with_capacity_and_hasher(128, BuildHasherDefault::default()),
            scratch: Region::default(),
            searcher: Searcher::default(),
        };
        let (mut start, mut non_consuming) = (0_usize, (0_usize, 0_usize));
        loop {
            let check_pop = non_consuming == (start, self.stack.len());
            while self
                .proto_starts
                .last()
                .is_some_and(|&s| s >= self.stack.len())
            {
                self.proto_starts.pop();
            }
            let Some((matched, pat_idx, from_proto, would_loop)) =
                self.find_best(&mut line, start, check_pop)?
            else {
                break;
            };
            if would_loop {
                let Some((off, _)) = text[start..].char_indices().nth(1) else {
                    break;
                };
                start += off;
                continue;
            }
            let (_, me) = matched.pos(0).expect("whole match");
            let pat = grammar::match_pattern(pat_idx);
            if me <= start && matches!(pat.operation, Operation::Push(_)) {
                non_consuming = (me, self.stack.len() + 1);
            }
            start = me;
            if from_proto {
                self.proto_starts.push(self.stack.len());
            }
            let top = self.stack.last().ok_or(ParseError::MissingMainContext)?;
            self.exec_pattern(text, &matched, pat, grammar::context(top.context), &mut ops);
        }
        Ok(ops)
    }

    fn find_best(
        &self,
        line: &mut Line<'_>,
        start: usize,
        check_pop: bool,
    ) -> Result<Option<(Region, u32, bool, bool)>, ParseError> {
        let cur = self.stack.last().ok_or(ParseError::MissingMainContext)?;
        let ctx = grammar::context(cur.context);
        let ps = self.proto_starts.last().copied().unwrap_or(0);
        let mut chain: Vec<_> = self.stack[ps..]
            .iter()
            .flat_map(|l| {
                l.prototypes
                    .iter()
                    .map(move |&p| (true, p, l.captures.as_ref()))
            })
            .collect();
        if let Some(proto) = ctx.prototype {
            chain.push((false, proto, None));
        }
        chain.push((false, cur.context, cur.captures.as_ref()));
        let (mut min_start, mut best, mut pop_loop) = (usize::MAX, None, false);
        for (from_proto, chained, captures) in chain {
            for &idx in line.syntaxes.patterns(chained) {
                let pat = grammar::match_pattern(idx);
                let Some(reg) = self.search(line, start, idx, pat, captures)? else {
                    continue;
                };
                let (ms, me) = reg.pos(0).expect("whole match");
                if ms < min_start || (ms == min_start && pop_loop) {
                    min_start = ms;
                    pop_loop = check_pop && me <= start && matches!(pat.operation, Operation::Pop);
                    if matches!(pat.operation, Operation::Push(_))
                        && self.stack.len() >= PUSH_DEPTH_MAX
                    {
                        return Ok(None);
                    }
                    best = Some((reg, idx, from_proto, pop_loop));
                    if ms == start && !pop_loop {
                        return Ok(best);
                    }
                }
            }
        }
        Ok(best)
    }

    fn search(
        &self,
        line: &mut Line<'_>,
        start: usize,
        idx: u32,
        pat: &MatchPattern,
        captures: Option<&(Region, String)>,
    ) -> Result<Option<Region>, ParseError> {
        match line.cache.get(&idx) {
            Some(Some(r)) if r.pos(0).expect("cached").0 >= start => return Ok(Some(r.clone())),
            Some(None) => return Ok(None),
            _ => {}
        }
        let substituted;
        let (regex, can_cache) = match (pat.has_captures, captures) {
            (true, Some((reg, cap_text))) => {
                let src = substitute_backrefs(
                    super::syntaxes::regexes()[pat.regex as usize],
                    reg,
                    cap_text,
                );
                substituted = Regex::new(&src).map_err(ParseError::Regex)?;
                (&substituted, false)
            }
            _ => (line.syntaxes.regex(pat.regex), true),
        };
        if matches!(
            regex.search(line.text, start, &mut line.scratch, &mut line.searcher),
            Ok(true)
        ) {
            let (ms, me) = line.scratch.pos(0).expect("whole match");
            let active = match pat.operation {
                Operation::None => ms != me,
                Operation::Push(_) => self.stack.len() < PUSH_DEPTH_MAX,
                Operation::Set(_) | Operation::Pop => true,
            };
            if active {
                if can_cache {
                    line.cache.insert(idx, Some(line.scratch.clone()));
                }
                return Ok(Some(line.scratch.clone()));
            }
        } else if can_cache {
            line.cache.insert(idx, None);
        }
        Ok(None)
    }

    fn exec_pattern(
        &mut self,
        text: &str,
        regions: &Region,
        pat: &MatchPattern,
        level_ctx: &'static Context,
        ops: &mut Vec<(usize, ScopeStackOp)>,
    ) {
        let (ms, me) = regions.pos(0).expect("whole match");
        push_meta_ops(true, ms, level_ctx, pat.operation, ops);
        ops.extend(
            pat.scope
                .iter()
                .map(|&s| (ms, ScopeStackOp::Push(grammar::scope(s)))),
        );
        if !pat.captures.is_empty() {
            let mut map = Vec::new();
            for &(group, scopes) in &*pat.captures {
                let Some((cs, ce)) = regions.pos(group).filter(|&(s, e)| s != e) else {
                    continue;
                };
                let len = i64::try_from(ce - cs).expect("line length");
                map.extend(
                    scopes
                        .iter()
                        .map(|&s| ((cs, -len), ScopeStackOp::Push(grammar::scope(s)))),
                );
                map.push(((ce, i64::MIN), ScopeStackOp::Pop(scopes.len())));
            }
            map.sort_by_key(|e| e.0);
            ops.extend(map.into_iter().map(|((p, _), op)| (p, op)));
        }
        if !pat.scope.is_empty() {
            ops.push((me, ScopeStackOp::Pop(pat.scope.len())));
        }
        push_meta_ops(false, me, level_ctx, pat.operation, ops);
        let (refs, old_protos) = match pat.operation {
            Operation::Push(refs) => (refs, None),
            Operation::Set(refs) => (refs, self.stack.pop().map(|l| l.prototypes)),
            Operation::Pop => {
                self.stack.pop();
                return;
            }
            Operation::None => return,
        };
        for (i, &ctx_id) in refs.iter().enumerate() {
            let mut prototypes = if i == 0 {
                old_protos.clone().unwrap_or_default()
            } else {
                Vec::new()
            };
            if i + 1 == refs.len()
                && let Some(proto) = pat.with_prototype
            {
                prototypes.push(proto);
            }
            let backrefs = grammar::context(ctx_id).uses_backrefs
                || prototypes
                    .iter()
                    .any(|&p| grammar::context(p).uses_backrefs);
            self.stack.push(StateLevel {
                context: ctx_id,
                prototypes,
                captures: backrefs.then(|| (regions.clone(), text.to_owned())),
            });
        }
    }
}

fn push_meta_ops(
    initial: bool,
    index: usize,
    cur: &Context,
    op: Operation,
    ops: &mut Vec<(usize, ScopeStackOp)>,
) {
    match op {
        Operation::Pop => {
            let scopes = if initial {
                cur.meta_content_scope
            } else {
                cur.meta_scope
            };
            if !scopes.is_empty() {
                ops.push((index, ScopeStackOp::Pop(scopes.len())));
            }
            if !initial && cur.clear_scopes.is_some() {
                ops.push((index, ScopeStackOp::Restore));
            }
        }
        Operation::Push(refs) | Operation::Set(refs) => {
            let is_set = matches!(op, Operation::Set(_));
            if initial {
                if is_set && cur.clear_scopes.is_some() {
                    ops.push((index, ScopeStackOp::Restore));
                }
            } else {
                let repush = (is_set
                    && (!cur.meta_scope.is_empty() || !cur.meta_content_scope.is_empty()))
                    || refs.iter().any(|&r| {
                        let c = grammar::context(r);
                        !c.meta_content_scope.is_empty() || (c.clear_scopes.is_some() && is_set)
                    });
                if !repush {
                    return;
                }
                let mut pops: usize = refs
                    .iter()
                    .map(|&r| grammar::context(r).meta_scope.len())
                    .sum();
                if is_set {
                    pops += cur.meta_content_scope.len() + cur.meta_scope.len();
                }
                if pops > 0 {
                    ops.push((index, ScopeStackOp::Pop(pops)));
                }
            }
            for &r in &*refs {
                let c = grammar::context(r);
                if (initial != is_set)
                    && let Some(amt) = c.clear_scopes
                {
                    ops.push((index, ScopeStackOp::Clear(amt)));
                }
                ops.extend(
                    c.meta_scope
                        .iter()
                        .map(|&s| (index, ScopeStackOp::Push(grammar::scope(s)))),
                );
                if !initial {
                    ops.extend(
                        c.meta_content_scope
                            .iter()
                            .map(|&s| (index, ScopeStackOp::Push(grammar::scope(s)))),
                    );
                }
            }
        }
        Operation::None => {}
    }
}

fn substitute_backrefs(source: &str, region: &Region, text: &str) -> String {
    let (mut out, mut esc) = (String::with_capacity(source.len()), false);
    for ch in source.chars() {
        if esc && let Some(d) = ch.to_digit(10) {
            if let Some((s, e)) = region.pos(d as usize) {
                for c in text[s..e].chars() {
                    if "\\.+*?()|[]{}^$#&-~".contains(c) {
                        out.push('\\');
                    }
                    out.push(c);
                }
            }
        } else if esc {
            out.push('\\');
            out.push(ch);
        } else if ch != '\\' {
            out.push(ch);
        }
        esc = ch == '\\' && !esc;
    }
    if esc {
        out.push('\\');
    }
    out
}
