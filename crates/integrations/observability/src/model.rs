use std::{
    borrow::Cow,
    hash::{Hash, Hasher},
    time::SystemTime,
};

pub type Text = Cow<'static, str>;

#[derive(Clone, Debug)]
pub enum Value {
    Bool(bool),
    I64(i64),
    F64(f64),
    String(Text),
    Strings(Vec<Text>),
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::I64(a), Self::I64(b)) => a == b,
            (Self::F64(a), Self::F64(b)) => a.to_bits() == b.to_bits(),
            (Self::String(a), Self::String(b)) => a == b,
            (Self::Strings(a), Self::Strings(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for Value {}

impl Hash for Value {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            Self::Bool(v) => v.hash(state),
            Self::I64(v) => v.hash(state),
            Self::F64(v) => v.to_bits().hash(state),
            Self::String(v) => v.hash(state),
            Self::Strings(v) => v.hash(state),
        }
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}
impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Self::I64(v)
    }
}
impl From<f64> for Value {
    fn from(v: f64) -> Self {
        Self::F64(v)
    }
}
impl From<&'static str> for Value {
    fn from(v: &'static str) -> Self {
        Self::String(Cow::Borrowed(v))
    }
}
impl From<String> for Value {
    fn from(v: String) -> Self {
        Self::String(Cow::Owned(v))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct KeyValue {
    pub key: Text,
    pub value: Value,
}

impl KeyValue {
    pub fn new(key: impl Into<Text>, value: impl Into<Value>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpanContext {
    pub trace_id: u128,
    pub span_id: u64,
    pub sampled: bool,
}

impl SpanContext {
    pub const INVALID: Self = Self {
        trace_id: 0,
        span_id: 0,
        sampled: false,
    };

    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.trace_id != 0 && self.span_id != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpanKind {
    Client,
    Server,
    Producer,
    Consumer,
    Internal,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
    #[default]
    Unset,
    Error(Text),
    Ok,
}

#[derive(Clone, Debug)]
pub struct Event {
    pub name: Text,
    pub timestamp: SystemTime,
    pub attributes: Vec<KeyValue>,
    pub dropped_attributes_count: u32,
}

#[derive(Clone, Debug)]
pub struct SpanData {
    pub context: SpanContext,
    pub parent_span_id: u64,
    pub kind: SpanKind,
    pub name: Text,
    pub start_time: SystemTime,
    pub end_time: SystemTime,
    pub attributes: Vec<KeyValue>,
    pub dropped_attributes_count: u32,
    pub events: Vec<Event>,
    pub dropped_events_count: u32,
    pub links: Vec<SpanContext>,
    pub dropped_links_count: u32,
    pub status: Status,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    pub name: Text,
    pub version: Option<Text>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Resource {
    pub attributes: Vec<KeyValue>,
    pub schema_url: Option<Text>,
}

impl Resource {
    pub fn insert(&mut self, pair: KeyValue) {
        match self.attributes.iter_mut().find(|h| h.key == pair.key) {
            Some(h) => h.value = pair.value,
            None => self.attributes.push(pair),
        }
    }

    pub fn merge(&self, other: &Self) -> Self {
        if self.attributes.is_empty() && self.schema_url.is_none() {
            return other.clone();
        }
        if other.attributes.is_empty() && other.schema_url.is_none() {
            return self.clone();
        }
        let mut merged = Self {
            attributes: self.attributes.clone(),
            schema_url: match (&self.schema_url, &other.schema_url) {
                (Some(a), Some(b)) if a == b => Some(a.clone()),
                (Some(_), Some(_)) | (None, None) => None,
                (None, Some(u)) | (Some(u), None) => Some(u.clone()),
            },
        };
        for pair in &other.attributes {
            merged.insert(pair.clone());
        }
        merged
    }
}

#[derive(Debug)]
pub enum ExportError {
    AlreadyShutdown,
    Timeout(std::time::Duration),
    InternalFailure(String),
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyShutdown => f.write_str("Shutdown already invoked"),
            Self::Timeout(t) => write!(f, "Operation timed out after {t:?}"),
            Self::InternalFailure(r) => write!(f, "Operation failed: {r}"),
        }
    }
}

impl std::error::Error for ExportError {}

pub(crate) type Exported = Result<(), ExportError>;
