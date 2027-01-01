use std::{cmp::Ordering, error::Error, fmt, str::FromStr};

use nanocode_trace::{
    Interest, LevelFilter, Metadata,
    metadata::ParseLevelFilterError,
    span::{Attributes, Id, Record},
};

use crate::{env_filter::EnvFilter, subscriber::Filter};

#[derive(Debug)]
pub struct ParseError(ParseErrorKind);

#[derive(Debug)]
enum ParseErrorKind {
    Field(Box<dyn Error + Send + Sync>),
    Level(ParseLevelFilterError),
    Other(Option<&'static str>),
}

impl ParseError {
    pub(crate) const fn new() -> Self {
        Self(ParseErrorKind::Other(None))
    }
    pub(crate) const fn message(msg: &'static str) -> Self {
        Self(ParseErrorKind::Other(Some(msg)))
    }
    pub(crate) fn field(src: Box<dyn Error + Send + Sync>) -> Self {
        Self(ParseErrorKind::Field(src))
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            ParseErrorKind::Other(None) => f.pad("invalid filter directive"),
            ParseErrorKind::Other(Some(m)) => write!(f, "invalid filter directive: {m}"),
            ParseErrorKind::Level(l) => fmt::Display::fmt(l, f),
            ParseErrorKind::Field(e) => write!(f, "invalid field filter: {e}"),
        }
    }
}

impl Error for ParseError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.0 {
            ParseErrorKind::Other(_) => None,
            ParseErrorKind::Level(l) => Some(l),
            ParseErrorKind::Field(e) => Some(e.as_ref()),
        }
    }
}

impl From<ParseLevelFilterError> for ParseError {
    fn from(level: ParseLevelFilterError) -> Self {
        Self(ParseErrorKind::Level(level))
    }
}

pub(crate) trait Match {
    fn cares_about(&self, meta: &Metadata<'_>) -> bool;
    fn level(&self) -> LevelFilter;
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DirectiveSet<T> {
    directives: Vec<T>,
    pub(crate) max_level: LevelFilter,
}

impl<T> Default for DirectiveSet<T> {
    fn default() -> Self {
        Self {
            directives: Vec::new(),
            max_level: LevelFilter::OFF,
        }
    }
}

impl<T: Match + Ord> DirectiveSet<T> {
    pub(crate) fn directives(&self) -> std::slice::Iter<'_, T> {
        self.directives.iter()
    }
    pub(crate) const fn is_empty(&self) -> bool {
        self.directives.is_empty()
    }
    pub(crate) fn directives_for<'a>(
        &'a self,
        meta: &'a Metadata<'a>,
    ) -> impl Iterator<Item = &'a T> + 'a {
        self.directives().filter(move |d| d.cares_about(meta))
    }
    pub(crate) fn add(&mut self, directive: T) {
        self.max_level = self.max_level.max(directive.level());
        match self.directives.binary_search(&directive) {
            Ok(i) => self.directives[i] = directive,
            Err(i) => self.directives.insert(i, directive),
        }
    }
}

impl<T: Match + Ord> FromIterator<T> for DirectiveSet<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        let mut set = Self::default();
        iter.into_iter().for_each(|d| set.add(d));
        set
    }
}

impl DirectiveSet<StaticDirective> {
    pub(crate) fn enabled(&self, meta: &Metadata<'_>) -> bool {
        self.directives_for(meta)
            .next()
            .is_some_and(|d| d.level >= *meta.level())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StaticDirective {
    pub(crate) target: Option<String>,
    pub(crate) field_names: Vec<String>,
    pub(crate) level: LevelFilter,
}

impl Ord for StaticDirective {
    fn cmp(&self, other: &Self) -> Ordering {
        self.target
            .as_ref()
            .map(String::len)
            .cmp(&other.target.as_ref().map(String::len))
            .then_with(|| self.field_names.len().cmp(&other.field_names.len()))
            .then_with(|| {
                self.target
                    .cmp(&other.target)
                    .then_with(|| self.field_names[..].cmp(&other.field_names[..]))
            })
            .reverse()
    }
}

impl PartialOrd for StaticDirective {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Match for StaticDirective {
    fn cares_about(&self, meta: &Metadata<'_>) -> bool {
        if let Some(t) = &self.target
            && !meta.target().starts_with(t.as_str())
        {
            return false;
        }
        if meta.is_event() && !self.field_names.is_empty() {
            let fields = meta.fields();
            return self.field_names.iter().all(|n| fields.field(n).is_some());
        }
        true
    }
    fn level(&self) -> LevelFilter {
        self.level
    }
}

impl FromStr for StaticDirective {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut parts = text.split('=');
        let part0 = parts
            .next()
            .ok_or_else(|| ParseError::message("string must not be empty"))?;
        if let Some(part1) = parts.next() {
            if parts.next().is_some() {
                return Err(ParseError::message(
                    "too many '=' in filter directive, expected 0 or 1",
                ));
            }
            let mut split = part0.split("[{");
            let target = split.next().map(String::from);
            let mut field_names = Vec::new();
            if let Some(fields) = split.next() {
                if split.next().is_some() {
                    return Err(ParseError::message(
                        "too many '[{' in filter directive, expected 0 or 1",
                    ));
                }
                let Some(inner) = fields.strip_suffix("}]") else {
                    return Err(ParseError::message("expected fields list to end with '}]'"));
                };
                field_names.extend(inner.split(',').filter(|n| !n.is_empty()).map(String::from));
            }
            return Ok(Self {
                target,
                field_names,
                level: part1.parse()?,
            });
        }
        Ok(match part0.parse::<LevelFilter>() {
            Ok(level) => Self {
                target: None,
                field_names: Vec::new(),
                level,
            },
            Err(_) => Self {
                target: Some(part0.to_owned()),
                field_names: Vec::new(),
                level: LevelFilter::TRACE,
            },
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Targets(DirectiveSet<StaticDirective>);

impl FromStr for Targets {
    type Err = ParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        text.split(',')
            .map(StaticDirective::from_str)
            .collect::<Result<DirectiveSet<_>, _>>()
            .map(Self)
    }
}

impl Filter for Targets {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        self.0.enabled(meta)
    }
    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        if self.0.enabled(meta) {
            Interest::always()
        } else {
            Interest::never()
        }
    }
    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(self.0.max_level)
    }
}

pub struct FilterFn<F>(pub F);

impl<F: Fn(&Metadata<'_>) -> bool + Send + Sync + 'static> Filter for FilterFn<F> {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        (self.0)(meta)
    }
    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        if (self.0)(meta) {
            Interest::always()
        } else {
            Interest::never()
        }
    }
}

pub struct And<A, B>(pub A, pub B);

impl<A: Filter, B: Filter> Filter for And<A, B> {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        self.0.enabled(meta) && self.1.enabled(meta)
    }
    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        let first = self.0.callsite_enabled(meta);
        if first.is_never() {
            return first;
        }
        let second = self.1.callsite_enabled(meta);
        if !second.is_always() { second } else { first }
    }
    fn max_level_hint(&self) -> Option<LevelFilter> {
        self.0.max_level_hint().min(self.1.max_level_hint())
    }
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id) {
        self.0.on_new_span(attrs, id);
        self.1.on_new_span(attrs, id);
    }
    fn on_record(&self, id: &Id, values: &Record<'_>) {
        self.0.on_record(id, values);
        self.1.on_record(id, values);
    }
    fn on_enter(&self, id: &Id) {
        self.0.on_enter(id);
        self.1.on_enter(id);
    }
    fn on_exit(&self, id: &Id) {
        self.0.on_exit(id);
        self.1.on_exit(id);
    }
    fn on_close(&self, id: &Id) {
        self.0.on_close(id);
        self.1.on_close(id);
    }
}

pub fn scope(directives: &str) -> Result<Box<dyn Filter>, ParseError> {
    let filter = EnvFilter::try_new(directives)?;
    let targets: Vec<_> = directives
        .split(',')
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .collect();
    if targets.is_empty() || directives.contains('[') {
        return Ok(Box::new(filter));
    }
    Ok(Box::new(targets.join(",").parse::<Targets>()?))
}
