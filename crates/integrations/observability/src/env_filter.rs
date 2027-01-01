use std::{
    cell::RefCell,
    cmp::Ordering,
    collections::HashMap,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering as Atomic},
    },
};

use nanocode_sync::AtomMap;
use nanocode_trace::{
    Interest, Level, LevelFilter, Metadata,
    callsite::Identifier,
    field::{Field, Visit},
    level_filters::STATIC_MAX_LEVEL,
    span::{Attributes, Id, Record},
};

use crate::{
    filter::{DirectiveSet, Match, ParseError, StaticDirective},
    format::{Color, Style},
    pattern::Pattern,
    subscriber::Filter,
};

thread_local! {
    static SCOPES: RefCell<Vec<(u64, Vec<LevelFilter>)>> = const { RefCell::new(Vec::new()) };
}

static NEXT_FILTER: AtomicU64 = AtomicU64::new(0);

pub struct EnvFilter {
    statics: DirectiveSet<StaticDirective>,
    dynamics: DirectiveSet<Directive>,
    has_dynamics: bool,
    by_id: AtomMap<Id, Arc<SpanMatcher>>,
    by_callsite: AtomMap<Identifier, Arc<CallsiteMatcher>>,
    key: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Directive {
    in_span: Option<String>,
    fields: Vec<FieldMatch>,
    target: Option<String>,
    level: LevelFilter,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FieldMatch {
    name: String,
    value: Option<ValueMatch>,
}

#[derive(Clone, Debug)]
enum ValueMatch {
    Bool(bool),
    F64(f64),
    U64(u64),
    I64(i64),
    NaN,
    Pattern(Arc<(Pattern, String)>),
}

struct CallsiteMatcher(Vec<(HashMap<Field, ValueMatch>, LevelFilter)>, LevelFilter);
struct SpanMatch(
    HashMap<Field, (ValueMatch, AtomicBool)>,
    LevelFilter,
    AtomicBool,
);
struct SpanMatcher(Vec<SpanMatch>, LevelFilter);

impl ValueMatch {
    const fn rank(&self) -> u8 {
        match self {
            Self::Bool(_) => 0,
            Self::F64(_) => 1,
            Self::NaN => 2,
            Self::U64(_) => 3,
            Self::I64(_) => 4,
            Self::Pattern(_) => 5,
        }
    }

    fn parse(s: &str) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        if let Ok(v) = s.parse::<bool>() {
            return Ok(Self::Bool(v));
        }
        if let Ok(v) = s.parse::<u64>() {
            return Ok(Self::U64(v));
        }
        if let Ok(v) = s.parse::<i64>() {
            return Ok(Self::I64(v));
        }
        if let Ok(v) = s.parse::<f64>() {
            return Ok(if v.is_nan() { Self::NaN } else { Self::F64(v) });
        }
        Ok(Self::Pattern(Arc::new((Pattern::new(s)?, s.to_owned()))))
    }
}

impl PartialEq for ValueMatch {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::F64(a), Self::F64(b)) => a == b,
            (Self::U64(a), Self::U64(b)) => a == b,
            (Self::I64(a), Self::I64(b)) => a == b,
            (Self::NaN, Self::NaN) => true,
            (Self::Pattern(a), Self::Pattern(b)) => a.1 == b.1,
            _ => false,
        }
    }
}

impl Eq for ValueMatch {}

impl Ord for ValueMatch {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Bool(a), Self::Bool(b)) => a.cmp(b),
            (Self::F64(a), Self::F64(b)) => a.partial_cmp(b).expect("no NaN"),
            (Self::NaN, Self::NaN) => Ordering::Equal,
            (Self::U64(a), Self::U64(b)) => a.cmp(b),
            (Self::I64(a), Self::I64(b)) => a.cmp(b),
            (Self::Pattern(a), Self::Pattern(b)) => a.1.cmp(&b.1),
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

impl PartialOrd for ValueMatch {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for ValueMatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool(v) => v.fmt(f),
            Self::F64(v) => v.fmt(f),
            Self::NaN => f64::NAN.fmt(f),
            Self::I64(v) => v.fmt(f),
            Self::U64(v) => v.fmt(f),
            Self::Pattern(v) => v.1.fmt(f),
        }
    }
}

impl Ord for FieldMatch {
    fn cmp(&self, other: &Self) -> Ordering {
        self.value
            .is_some()
            .cmp(&other.value.is_some())
            .then_with(|| self.name.cmp(&other.name))
            .then_with(|| self.value.cmp(&other.value))
    }
}

impl PartialOrd for FieldMatch {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for FieldMatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)?;
        if let Some(v) = &self.value {
            write!(f, "={v}")?;
        }
        Ok(())
    }
}

fn parse_level(s: &str) -> Result<LevelFilter, ParseError> {
    if s.is_empty() {
        Ok(LevelFilter::TRACE)
    } else {
        Ok(s.parse()?)
    }
}

impl Directive {
    fn parse(from: &str) -> Result<Self, ParseError> {
        let s = from.trim();
        let first = s.chars().next().ok_or_else(ParseError::new)?;
        if first != '[' && !matches!(first, '-' | ':' | '_') && !first.is_alphanumeric() {
            return Err(ParseError::new());
        }
        let open = s.find('[');
        let eq = s.find('=');
        if let Some(pos) = open
            && eq.is_none_or(|e| pos < e)
        {
            let target = (!s[..pos].is_empty()).then(|| s[..pos].to_owned());
            let (inside, after) = s[pos + 1..].split_once(']').ok_or_else(ParseError::new)?;
            let level = if after.is_empty() {
                LevelFilter::TRACE
            } else if let Some(lvl) = after.strip_prefix('=') {
                parse_level(lvl)?
            } else {
                return Err(ParseError::new());
            };
            let (in_span, fields) = if let Some((span_part, rest)) = inside.split_once('{') {
                let inner = rest.strip_suffix('}').ok_or_else(ParseError::new)?;
                let mut fields = Vec::new();
                for part in inner.split(',') {
                    if part.is_empty() {
                        return Err(ParseError::new());
                    }
                    let mut p = part.split('=');
                    let name = p.next().unwrap_or_default().to_owned();
                    let value = p
                        .next()
                        .map(ValueMatch::parse)
                        .transpose()
                        .map_err(ParseError::field)?;
                    fields.push(FieldMatch { name, value });
                }
                (
                    (!span_part.is_empty()).then(|| span_part.to_owned()),
                    fields,
                )
            } else {
                (Some(inside.to_owned()), Vec::new())
            };
            return Ok(Self {
                in_span,
                fields,
                target,
                level,
            });
        }
        if let Some((t, lvl)) = s.split_once('=') {
            return Ok(Self {
                in_span: None,
                fields: Vec::new(),
                target: Some(t.to_owned()),
                level: parse_level(lvl)?,
            });
        }
        let (level, target) = match s.parse::<LevelFilter>() {
            Ok(level) => (level, None),
            Err(_) => (LevelFilter::TRACE, Some(s.to_owned())),
        };
        Ok(Self {
            in_span: None,
            fields: Vec::new(),
            target,
            level,
        })
    }

    fn to_static(&self) -> Option<StaticDirective> {
        if self.in_span.is_some() || self.fields.iter().any(|f| f.value.is_some()) {
            return None;
        }
        Some(StaticDirective {
            target: self.target.clone(),
            field_names: self.fields.iter().map(|f| f.name.clone()).collect(),
            level: self.level,
        })
    }

    fn field_matcher(
        &self,
        meta: &Metadata<'_>,
    ) -> Option<(HashMap<Field, ValueMatch>, LevelFilter)> {
        let fs = meta.fields();
        let mut fields = HashMap::new();
        for FieldMatch { name, value } in &self.fields {
            let field = fs.field(name)?;
            if let Some(value) = value {
                fields.insert(field, value.clone());
            }
        }
        Some((fields, self.level))
    }
}

impl Match for Directive {
    fn cares_about(&self, meta: &Metadata<'_>) -> bool {
        self.target
            .as_deref()
            .is_none_or(|t| meta.target().starts_with(t))
            && self.in_span.as_deref().is_none_or(|n| n == meta.name())
            && {
                let fs = meta.fields();
                self.fields.iter().all(|f| fs.field(&f.name).is_some())
            }
    }
    fn level(&self) -> LevelFilter {
        self.level
    }
}

impl Ord for Directive {
    fn cmp(&self, other: &Self) -> Ordering {
        self.target
            .as_ref()
            .map(String::len)
            .cmp(&other.target.as_ref().map(String::len))
            .then_with(|| self.in_span.is_some().cmp(&other.in_span.is_some()))
            .then_with(|| self.fields.len().cmp(&other.fields.len()))
            .then_with(|| self.target.cmp(&other.target))
            .then_with(|| self.in_span.cmp(&other.in_span))
            .then_with(|| self.fields[..].cmp(&other.fields[..]))
            .reverse()
    }
}

impl PartialOrd for Directive {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Directive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut wrote = false;
        if let Some(t) = &self.target {
            f.write_str(t)?;
            wrote = true;
        }
        if self.in_span.is_some() || !self.fields.is_empty() {
            f.write_str("[")?;
            if let Some(s) = &self.in_span {
                f.write_str(s)?;
            }
            if let Some((first, rest)) = self.fields.split_first() {
                write!(f, "{{{first}")?;
                for field in rest {
                    write!(f, ",{field}")?;
                }
                f.write_str("}")?;
            }
            f.write_str("]")?;
            wrote = true;
        }
        if wrote {
            f.write_str("=")?;
        }
        self.level.fmt(f)
    }
}

impl DirectiveSet<Directive> {
    fn matcher(&self, meta: &Metadata<'_>) -> Option<CallsiteMatcher> {
        let mut base = None;
        let matches: Vec<_> = self
            .directives_for(meta)
            .filter_map(|d| {
                if let Some(m) = d.field_matcher(meta) {
                    return Some(m);
                }
                if base.is_none_or(|b| d.level > b) {
                    base = Some(d.level);
                }
                None
            })
            .collect();
        (base.is_some() || !matches.is_empty())
            .then(|| CallsiteMatcher(matches, base.unwrap_or(LevelFilter::OFF)))
    }
}

impl CallsiteMatcher {
    fn to_span_match(&self, attrs: &Attributes<'_>) -> SpanMatcher {
        let matches = self
            .0
            .iter()
            .map(|(fields, level)| {
                let span = SpanMatch(
                    fields
                        .iter()
                        .map(|(f, v)| (f.clone(), (v.clone(), AtomicBool::new(false))))
                        .collect(),
                    *level,
                    AtomicBool::new(false),
                );
                attrs.record(&mut MatchVisitor(&span));
                span
            })
            .collect();
        SpanMatcher(matches, self.1)
    }
}

impl SpanMatch {
    fn is_matched(&self) -> bool {
        if self.2.load(Atomic::Acquire) {
            return true;
        }
        let ok = self.0.values().all(|(_, m)| m.load(Atomic::Acquire));
        if ok {
            self.2.store(true, Atomic::Release);
        }
        ok
    }
}

struct MatchVisitor<'a>(&'a SpanMatch);

impl MatchVisitor<'_> {
    fn check(&self, field: &Field, pred: impl FnOnce(&ValueMatch) -> bool) {
        if let Some((exp, matched)) = self.0.0.get(field)
            && pred(exp)
        {
            matched.store(true, Atomic::Release);
        }
    }
}

impl Visit for MatchVisitor<'_> {
    fn record_f64(&mut self, f: &Field, v: f64) {
        self.check(f, |e| match e {
            ValueMatch::NaN => v.is_nan(),
            ValueMatch::F64(exp) => (v - *exp).abs() < f64::EPSILON,
            _ => false,
        });
    }
    fn record_i64(&mut self, f: &Field, v: i64) {
        self.check(f, |e| match e {
            ValueMatch::I64(exp) => v == *exp,
            ValueMatch::U64(exp) => Ok(v) == i64::try_from(*exp),
            _ => false,
        });
    }
    fn record_u64(&mut self, f: &Field, v: u64) {
        self.check(f, |e| matches!(e, ValueMatch::U64(exp) if v == *exp));
    }
    fn record_bool(&mut self, f: &Field, v: bool) {
        self.check(f, |e| matches!(e, ValueMatch::Bool(exp) if v == *exp));
    }
    fn record_str(&mut self, f: &Field, v: &str) {
        self.check(f, |e| matches!(e, ValueMatch::Pattern(p) if p.0.matches(v)));
    }
    fn record_debug(&mut self, f: &Field, v: &dyn fmt::Debug) {
        self.check(
            f,
            |e| matches!(e, ValueMatch::Pattern(p) if p.0.debug_matches(&v)),
        );
    }
}

impl EnvFilter {
    pub fn try_new(directives: &str) -> Result<Self, ParseError> {
        let directives = directives
            .split(',')
            .filter(|d| !d.is_empty())
            .map(Directive::parse)
            .collect::<Result<Vec<_>, _>>()?;
        let disabled: Vec<_> = directives
            .iter()
            .filter(|d| d.level > STATIC_MAX_LEVEL)
            .collect();
        if !disabled.is_empty() {
            warn_statically_disabled(&disabled);
        }
        let (dynamics, statics): (Vec<_>, Vec<_>) = directives
            .into_iter()
            .partition(|d| d.in_span.is_some() || !d.fields.is_empty());
        let statics = statics
            .iter()
            .chain(dynamics.iter())
            .filter_map(Directive::to_static)
            .collect();
        let dynamics: DirectiveSet<Directive> = dynamics.into_iter().collect();
        Ok(Self {
            has_dynamics: !dynamics.is_empty(),
            statics,
            dynamics,
            by_id: AtomMap::new(),
            by_callsite: AtomMap::new(),
            key: NEXT_FILTER.fetch_add(1, Atomic::Relaxed),
        })
    }

    fn with_scope(&self, change: impl FnOnce(&mut Vec<LevelFilter>)) {
        SCOPES.with(|scopes| {
            let mut scopes = scopes.borrow_mut();
            let pos = scopes
                .iter()
                .position(|(k, _)| *k == self.key)
                .unwrap_or_else(|| {
                    scopes.push((self.key, Vec::new()));
                    scopes.len() - 1
                });
            change(&mut scopes[pos].1);
            if scopes[pos].1.is_empty() {
                scopes.swap_remove(pos);
            }
        });
    }
}

impl Filter for EnvFilter {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        let level = meta.level();
        if self.has_dynamics
            && self.dynamics.max_level >= *level
            && ((meta.is_span() && self.by_callsite.contains_key(&meta.callsite()))
                || SCOPES.with(|s| {
                    s.borrow()
                        .iter()
                        .find(|(k, _)| *k == self.key)
                        .is_some_and(|(_, sc)| sc.iter().any(|f| f >= level))
                }))
        {
            return true;
        }
        self.statics.max_level >= *level && self.statics.enabled(meta)
    }

    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        if self.has_dynamics
            && meta.is_span()
            && let Some(m) = self.dynamics.matcher(meta)
        {
            self.by_callsite.insert(meta.callsite(), Arc::new(m));
            return Interest::always();
        }
        if self.statics.enabled(meta) {
            Interest::always()
        } else if self.has_dynamics {
            Interest::sometimes()
        } else {
            Interest::never()
        }
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        let has_val = self
            .dynamics
            .directives()
            .any(|d| d.fields.iter().any(|f| f.value.is_some()));
        Some(if has_val {
            LevelFilter::TRACE
        } else {
            self.statics.max_level.max(self.dynamics.max_level)
        })
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id) {
        if let Some(m) = self.by_callsite.get(&attrs.metadata().callsite()) {
            self.by_id
                .insert(id.clone(), Arc::new(m.to_span_match(attrs)));
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>) {
        if let Some(span) = self.by_id.get(id) {
            for m in &span.0 {
                values.record(&mut MatchVisitor(m));
            }
        }
    }

    fn on_enter(&self, id: &Id) {
        if let Some(span) = self.by_id.get(id) {
            let level = span
                .0
                .iter()
                .filter_map(|m| m.is_matched().then_some(m.1))
                .max()
                .unwrap_or(span.1);
            self.with_scope(|s| s.push(level));
        }
    }

    fn on_exit(&self, id: &Id) {
        if self.by_id.contains_key(id) {
            self.with_scope(|s| {
                s.pop();
            });
        }
    }

    fn on_close(&self, id: &Id) {
        if self.by_id.contains_key(id) {
            self.by_id.remove_if(id, |_| true);
        }
    }
}

fn warn_statically_disabled(disabled: &[&Directive]) {
    let bold = Style::new().bold();
    let blue = Color::Fixed(21).bold();
    eprintln!(
        "{}{} {}",
        Color::Yellow.bold().paint("warning"),
        bold.paint(":"),
        bold.paint("some trace filter directives would enable traces that are disabled statically")
    );
    for d in disabled {
        let target = d
            .target
            .as_ref()
            .map_or_else(|| "all targets".to_owned(), |t| format!("the `{t}` target"));
        let level = d.level.into_level().expect("=off");
        eprintln!(
            " {} `{d}` would enable the {level} level for {target}",
            blue.paint("|")
        );
    }
    eprintln!(
        " {} {} the static max level is `{STATIC_MAX_LEVEL}`",
        blue.paint("="),
        bold.paint("note:")
    );
    let (feature, earlier) = match STATIC_MAX_LEVEL.into_level() {
        Some(Level::TRACE) => unreachable!(),
        Some(Level::DEBUG) => ("max_level_debug", "TRACE "),
        Some(Level::INFO) => ("max_level_info", "DEBUG "),
        Some(Level::WARN) => ("max_level_warn", "INFO "),
        Some(Level::ERROR) => ("max_level_error", "WARN "),
        None => ("max_level_off", ""),
    };
    eprintln!(
        " {} {} to enable {earlier}logging, remove the `{feature}` feature from the `tracing` crate",
        blue.paint("="),
        bold.paint("help:")
    );
}
