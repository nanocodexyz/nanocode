use std::{
    any::Any,
    collections::VecDeque,
    fmt,
    iter::once,
    ops::Range,
    pin::pin,
    sync::{Arc, OnceLock, Weak},
};

use nanocode_bytes::Bytes;
use nanocode_digest::Hash;
use nanocode_sync::{SharedStr, Stream, StreamExt, stream};
use serde_json::{Value, value::RawValue};

use crate::{
    ClaudeError, ClaudeToolSpec,
    transport::layer::{BodyChunks, BodySource, BoxFuture, Error as LayerError},
    wire_cache::Encoded,
};

const OPEN: &str = ",\"messages\":[";
const SEP: &str = ",";

pub(crate) enum Raw {
    System(Arc<Encoded<Arc<Value>>>),
    Tools(Arc<Encoded<Vec<ClaudeToolSpec>>>),
    Owned(Box<RawValue>),
}
impl Raw {
    pub(crate) fn digest(&self) -> Option<Hash> {
        match self {
            Self::System(e) => Some(e.digest),
            Self::Tools(e) => Some(e.digest),
            Self::Owned(_) => None,
        }
    }
    fn get(&self) -> &str {
        match self {
            Self::System(e) => e.raw.get(),
            Self::Tools(e) => e.raw.get(),
            Self::Owned(r) => r.get(),
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Literal,
    System,
    Tools,
    Message,
}
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Splice {
    pub start: u32,
    pub end: u32,
    pub with: &'static str,
}
#[derive(Clone, Debug)]
enum Resident {
    Held(Arc<str>),
    Cached(Weak<str>),
}
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct PlannedMessage {
    key: Arc<str>,
    resident: Resident,
    original: u32,
    splices: Arc<[Splice]>,
    length: u32,
}
#[doc(hidden)]
#[must_use]
pub fn spliced(json: &str, splices: &[Splice]) -> String {
    let rm: usize = splices.iter().map(|s| (s.end - s.start) as usize).sum();
    let add: usize = splices.iter().map(|s| s.with.len()).sum();
    let (mut out, mut from) = (String::with_capacity(json.len() - rm + add), 0);
    for s in splices {
        assert!(from <= s.start as usize);
        out.push_str(&json[from..s.start as usize]);
        out.push_str(s.with);
        from = s.end as usize;
    }
    out.push_str(&json[from..]);
    assert_eq!(out.len(), json.len() - rm + add);
    out
}
impl PlannedMessage {
    #[must_use]
    pub fn held(key: Arc<str>, owner: Arc<str>, original: u32, splices: Arc<[Splice]>) -> Self {
        assert_eq!(owner.len(), original as usize);
        Self::new(key, Resident::Held(owner), original, splices)
    }
    #[must_use]
    pub fn cached(key: Arc<str>, owner: Weak<str>, original: u32, splices: Arc<[Splice]>) -> Self {
        Self::new(key, Resident::Cached(owner), original, splices)
    }
    fn new(key: Arc<str>, resident: Resident, original: u32, splices: Arc<[Splice]>) -> Self {
        let (mut from, mut len) = (0, u64::from(original));
        for s in splices.iter() {
            assert!(from <= s.start && s.start <= s.end && s.end <= original);
            from = s.end;
            len = len - u64::from(s.end - s.start) + s.with.len() as u64;
        }
        let length = u32::try_from(len).expect("spliced message fits u32");
        assert!(length > 0);
        Self {
            key,
            resident,
            original,
            splices,
            length,
        }
    }
    #[must_use]
    pub const fn length(&self) -> u32 {
        self.length
    }
    fn written(&self, json: Arc<str>, hold: Option<Arc<Hold>>) -> Result<Bytes, ClaudeError> {
        if json.len() != self.original as usize {
            return Err(ClaudeError::Protocol(format!(
                "message record {} holds {} bytes where its index records {}",
                self.key,
                json.len(),
                self.original
            )));
        }
        if self.splices.is_empty() {
            return Ok(held(Held::Shared(json), hold));
        }
        let (mut out, mut from) = (String::with_capacity(self.length as usize), 0);
        for s in self.splices.iter() {
            let (Some(kept), true) = (
                json.get(from..s.start as usize),
                json.is_char_boundary(s.end as usize),
            ) else {
                return Err(ClaudeError::Protocol(format!(
                    "message record {} does not split at its indexed tool results",
                    self.key
                )));
            };
            out.push_str(kept);
            out.push_str(s.with);
            from = s.end as usize;
        }
        out.push_str(json.get(from..).unwrap_or_default());
        assert_eq!(out.len(), self.length as usize);
        Ok(held(Held::Owned(out), hold))
    }
    fn resident(&self) -> Option<Arc<str>> {
        match &self.resident {
            Resident::Held(o) => Some(Arc::clone(o)),
            Resident::Cached(o) => o.upgrade(),
        }
    }
}
#[doc(hidden)]
pub type Hold = Box<dyn Any + Send + Sync>;
#[doc(hidden)]
pub struct RecordBatch {
    pub records: Vec<Arc<str>>,
    pub hold: Hold,
}
#[doc(hidden)]
pub trait RecordSource: Send + Sync {
    fn batch_bytes(&self) -> u64;
    fn hold(&self, bytes: u64) -> BoxFuture<'_, Result<Hold, ClaudeError>>;
    fn read(
        &self,
        keys: Vec<Arc<str>>,
        bytes: u64,
    ) -> BoxFuture<'_, Result<RecordBatch, ClaudeError>>;
}
pub(crate) enum Item {
    Bytes(Arc<str>),
    Slice(SharedStr),
    Planned(PlannedMessage),
}
impl Item {
    fn length(&self) -> usize {
        match self {
            Self::Bytes(j) => j.len(),
            Self::Slice(j) => j.len(),
            Self::Planned(p) => p.length as usize,
        }
    }
}
pub(crate) struct Parts {
    pub(crate) head: String,
    pub(crate) system: Option<Raw>,
    pub(crate) messages: Vec<Item>,
    pub(crate) middle: String,
    pub(crate) tools: Option<Raw>,
    pub(crate) tail: String,
    pub(crate) source: Option<Arc<dyn RecordSource>>,
}
pub(crate) struct Plan {
    parts: Parts,
    length: usize,
    whole: OnceLock<String>,
}
enum Held {
    Shared(Arc<str>),
    Slice(SharedStr),
    Owned(String),
}
impl AsRef<[u8]> for Held {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Shared(j) => j.as_bytes(),
            Self::Slice(j) => j.as_str().as_bytes(),
            Self::Owned(j) => j.as_bytes(),
        }
    }
}
struct Guarded<B, G>(B, #[allow(dead_code)] G);
impl<B: AsRef<[u8]>, G> AsRef<[u8]> for Guarded<B, G> {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}
fn held(bytes: Held, hold: Option<Arc<Hold>>) -> Bytes {
    Bytes::from_owner(Guarded(bytes, hold))
}
fn push_lits(ready: &mut VecDeque<Bytes>, lits: [(&str, Kind); 3]) {
    lits.into_iter()
        .filter(|(t, _)| !t.is_empty())
        .for_each(|(t, _)| {
            ready.push_back(Bytes::copy_from_slice(t.as_bytes()));
        });
}
impl Plan {
    pub(crate) fn new(parts: Parts) -> Self {
        let reads = parts.messages.iter().any(|i| {
            matches!(
                i,
                Item::Planned(PlannedMessage {
                    resident: Resident::Cached(_),
                    ..
                })
            )
        });
        assert!(!reads || parts.source.is_some());
        let mut plan = Self {
            parts,
            length: 0,
            whole: OnceLock::new(),
        };
        let tl = plan.parts.tools.as_ref().map_or(0, |r| r.get().len());
        plan.length = plan.messages_end() + plan.parts.middle.len() + tl + plan.parts.tail.len();
        assert!(plan.length > plan.parts.head.len() && plan.parts.tail.ends_with('}'));
        plan
    }
    pub(crate) const fn length(&self) -> usize {
        self.length
    }
    pub(crate) fn messages_start(&self) -> usize {
        self.parts.head.len() + self.parts.system.as_ref().map_or(0, |r| r.get().len()) + OPEN.len()
    }
    pub(crate) fn messages_end(&self) -> usize {
        let joined: usize = self.parts.messages.iter().map(Item::length).sum();
        self.messages_start() + joined + self.parts.messages.len().saturating_sub(1)
    }
    pub(crate) fn system_range(&self) -> Option<Range<usize>> {
        let r = self.parts.system.as_ref()?;
        Some(self.parts.head.len()..self.parts.head.len() + r.get().len())
    }
    pub(crate) fn tools_range(&self) -> Option<Range<usize>> {
        let r = self.parts.tools.as_ref()?;
        let s = self.messages_end() + self.parts.middle.len();
        Some(s..s + r.get().len())
    }
    pub(crate) fn resolved(&self) -> bool {
        self.parts
            .messages
            .iter()
            .all(|i| !matches!(i, Item::Planned(_)))
    }
    fn literals(&self) -> ([(&str, Kind); 3], [(&str, Kind); 3]) {
        let sys = self.parts.system.as_ref().map_or("", Raw::get);
        let tools = self.parts.tools.as_ref().map_or("", Raw::get);
        (
            [
                (&self.parts.head, Kind::Literal),
                (sys, Kind::System),
                (OPEN, Kind::Literal),
            ],
            [
                (&self.parts.middle, Kind::Literal),
                (tools, Kind::Tools),
                (&self.parts.tail, Kind::Literal),
            ],
        )
    }
    pub(crate) fn literal_pieces(&self) -> impl Iterator<Item = (&str, Kind)> {
        let (o, c) = self.literals();
        o.into_iter().chain(c).filter(|(p, _)| !p.is_empty())
    }
    pub(crate) fn pieces(&self) -> impl Iterator<Item = (&str, Kind)> {
        let (o, c) = self.literals();
        let msgs = self
            .parts
            .messages
            .iter()
            .enumerate()
            .flat_map(|(at, item)| {
                let json = match item {
                    Item::Bytes(j) => &**j,
                    Item::Slice(j) => j.as_str(),
                    Item::Planned(_) => "",
                };
                (at > 0)
                    .then_some((SEP, Kind::Message))
                    .into_iter()
                    .chain(once((json, Kind::Message)))
            });
        o.into_iter()
            .chain(msgs)
            .chain(c)
            .filter(|(p, k)| !p.is_empty() || *k == Kind::Message)
    }
    pub(crate) fn whole(&self) -> &str {
        self.whole.get_or_init(|| {
            assert!(self.resolved());
            let mut body = String::with_capacity(self.length);
            self.pieces().for_each(|(p, _)| body.push_str(p));
            assert_eq!(body.len(), self.length);
            assert!(body.ends_with('}'));
            body
        })
    }
    pub(crate) fn open(self: &Arc<Self>) -> impl Stream<Item = Result<Bytes, ClaudeError>> + use<> {
        let chunk_bytes = self
            .parts
            .source
            .as_ref()
            .and_then(|s| usize::try_from(s.batch_bytes()).ok())
            .unwrap_or(0);
        let op = Opening {
            plan: Arc::clone(self),
            next: 0,
            phase: 0,
            ready: VecDeque::new(),
            written: 0,
            pending: None,
            chunk_bytes,
        };
        stream::unfold(Some(op), |op| async move {
            let mut op = op?;
            match op.coalesced().await {
                Ok(Some(c)) => Some((Ok(c), Some(op))),
                Ok(None) => None,
                Err(e) => Some((Err(e), None)),
            }
        })
    }
    pub(crate) async fn collected(self: &Arc<Self>) -> Result<String, ClaudeError> {
        let mut body = Vec::with_capacity(self.length);
        let mut chunks = pin!(self.open());
        while let Some(c) = chunks.next().await {
            body.extend_from_slice(&c?);
        }
        assert_eq!(body.len(), self.length);
        String::from_utf8(body).map_err(|e| ClaudeError::Protocol(e.to_string()))
    }
    async fn push_batch(
        &self,
        at: usize,
        ready: &mut VecDeque<Bytes>,
    ) -> Result<usize, ClaudeError> {
        let limit = self.parts.source.as_ref().map_or(0, |s| s.batch_bytes());
        let (mut res, mut keys, mut bytes) = (Vec::new(), Vec::new(), 0_u64);
        for item in &self.parts.messages[at..] {
            let r = match item {
                Item::Planned(p) => p.resident(),
                _ => None,
            };
            if let (None, Item::Planned(p)) = (&r, item) {
                let orig = u64::from(p.original);
                if !keys.is_empty() && bytes + orig > limit {
                    break;
                }
                keys.push(Arc::clone(&p.key));
                bytes += orig;
            }
            res.push(r);
        }
        assert!(!res.is_empty());
        let end = at + res.len();
        let (mut recs, hold) = if keys.is_empty() {
            (Vec::new().into_iter(), None)
        } else {
            let wanted = keys.len();
            let b = self
                .parts
                .source
                .as_ref()
                .expect("source")
                .read(keys, bytes)
                .await?;
            if b.records.len() != wanted {
                return Err(ClaudeError::Protocol(format!(
                    "reading {wanted} message records returned {}",
                    b.records.len()
                )));
            }
            (b.records.into_iter(), Some(Arc::new(b.hold)))
        };
        for (off, (item, r)) in self.parts.messages[at..end].iter().zip(res).enumerate() {
            if at + off > 0 {
                ready.push_back(Bytes::from_static(SEP.as_bytes()));
            }
            let chunk = match item {
                Item::Bytes(j) => held(Held::Shared(Arc::clone(j)), None),
                Item::Slice(j) => held(Held::Slice(j.clone()), None),
                Item::Planned(p) => p.written(
                    r.or_else(|| recs.next()).expect("slot filled"),
                    hold.clone(),
                )?,
            };
            ready.push_back(chunk);
        }
        assert!(recs.next().is_none());
        Ok(end)
    }
}
struct Opening {
    plan: Arc<Plan>,
    next: usize,
    phase: u8,
    ready: VecDeque<Bytes>,
    written: usize,
    pending: Option<Bytes>,
    chunk_bytes: usize,
}
impl Opening {
    async fn coalesced(&mut self) -> Result<Option<Bytes>, ClaudeError> {
        let Some(first) = (match self.pending.take() {
            Some(c) => Some(c),
            None => self.advance().await?,
        }) else {
            return Ok(None);
        };
        if first.len() >= self.chunk_bytes {
            return Ok(Some(first));
        }
        let cap = self.chunk_bytes.min(self.plan.length);
        let hold = self
            .plan
            .parts
            .source
            .as_ref()
            .expect("source")
            .hold(cap as u64)
            .await?;
        let (mut joined, mut len) = (Vec::with_capacity(cap), first.len());
        joined.extend_from_slice(&first);
        drop(first);
        while let Some(c) = self.advance().await? {
            if len + c.len() > self.chunk_bytes {
                self.pending = Some(c);
                break;
            }
            len += c.len();
            joined.extend_from_slice(&c);
        }
        assert!(joined.len() <= cap && joined.len() == len && joined.len() <= self.chunk_bytes);
        Ok(Some(Bytes::from_owner(Guarded(joined, hold))))
    }
    async fn advance(&mut self) -> Result<Option<Bytes>, ClaudeError> {
        loop {
            if let Some(c) = self.ready.pop_front() {
                self.written += c.len();
                assert!(self.written <= self.plan.length);
                return Ok(Some(c));
            }
            let plan = Arc::clone(&self.plan);
            let (open, close) = plan.literals();
            match self.phase {
                0 => {
                    self.phase = 1;
                    push_lits(&mut self.ready, open);
                }
                1 if self.next < plan.parts.messages.len() => {
                    self.next = plan.push_batch(self.next, &mut self.ready).await?;
                }
                1 => {
                    self.phase = 2;
                    push_lits(&mut self.ready, close);
                }
                _ => {
                    assert_eq!(self.written, self.plan.length);
                    return Ok(None);
                }
            }
        }
    }
}
pub(crate) struct Source(Arc<Plan>);
impl From<Arc<Plan>> for Source {
    fn from(plan: Arc<Plan>) -> Self {
        Self(plan)
    }
}
impl BodySource for Source {
    fn length(&self) -> u64 {
        self.0.length() as u64
    }
    fn open(&self) -> BodyChunks {
        Box::pin(
            self.0
                .open()
                .map(|c| c.map_err(|e| LayerError::new(e.to_string()))),
        )
    }
}
impl fmt::Debug for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plan")
            .field("length", &self.length)
            .field("messages", &self.parts.messages.len())
            .finish_non_exhaustive()
    }
}
