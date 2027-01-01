use std::{
    borrow::{Borrow, Cow},
    collections::BTreeMap,
    fmt, mem,
    ops::Range,
    sync::{Arc, OnceLock},
};

use nanocode_sys::base64::STANDARD_NO_PAD;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use serde_json::value::RawValue;

use crate::{BlobKey, StateSummary, StoreError, StoreFuture};

pub const DIGEST_BYTES: usize = nanocode_digest::BLAKE3_OUTPUT_BYTES;
pub const VALUE_INLINE_BYTES: usize = crate::payload::INLINE_BYTES;
pub const PENDING_AFTER: &str = "accepted_after_model_call_index";
pub const COMPLETION_REQUEST_PREFIX: &str = "subagent-completion:";
pub const MOVED: &str = "moved";

#[derive(Deserialize)]
struct PendingMeta {
    accepted_after_model_call_index: Option<u64>,
    #[serde(default)]
    moved: bool,
}

#[must_use]
pub fn pending_after(metadata: &RawValue) -> Option<u64> {
    serde_json::from_str::<PendingMeta>(metadata.get())
        .ok()?
        .accepted_after_model_call_index
}

#[must_use]
pub fn moved_after(metadata: &RawValue) -> Option<u64> {
    let m = serde_json::from_str::<PendingMeta>(metadata.get()).ok()?;
    m.moved.then_some(m.accepted_after_model_call_index?)
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Digest([u8; DIGEST_BYTES]);

impl Digest {
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self(*nanocode_digest::blake3(bytes).as_bytes())
    }

    #[must_use]
    pub const fn from_bytes(bytes: [u8; DIGEST_BYTES]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; DIGEST_BYTES] {
        &self.0
    }

    #[must_use]
    pub fn key(&self) -> BlobKey {
        BlobKey::from_hash(&nanocode_digest::Hash::from_bytes(self.0))
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD_NO_PAD.encode(self.0))
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = <Cow<'de, str>>::deserialize(d)?;
        let bytes = STANDARD_NO_PAD
            .decode(text.as_bytes())
            .map_err(|e| serde::de::Error::custom(format!("digest is not base64: {e}")))?;
        let bytes: [u8; DIGEST_BYTES] = bytes.try_into().map_err(|b: Vec<u8>| {
            serde::de::Error::custom(format!("digest has {} bytes, not {DIGEST_BYTES}", b.len()))
        })?;
        Ok(Self(bytes))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct BlobRef(u32);

impl BlobRef {
    #[must_use]
    pub const fn index(self) -> u32 {
        self.0
    }

    #[must_use]
    pub const fn from_index(index: u32) -> Self {
        Self(index)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Value {
    Inline(Box<RawValue>),
    Blob(BlobRef),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BlockRef {
    pub model_out: u64,
    pub block: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    Prompt,
    Steer { message_id: Option<String> },
    Edit { edit_id: String },
    Harness,
    AgentMessage(Box<AgentMessageInput>),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentMessageInput {
    pub from: String,
    pub message_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Cancelled,
    Completed,
    Failed,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Running,
    Cancelling,
    Interrupted {
        note: String,
    },
    Retrying {
        attempts: u64,
        error: String,
        kind: String,
        retry_at: u64,
    },
    Finished {
        last: u64,
        outcome: Outcome,
        result: Box<RawValue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Base<V> {
    pub state: String,
    pub revision: u64,
    pub checkpoint: V,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Input<V> {
    pub turn: String,
    pub kind: InputKind,
    pub value: V,
    pub metadata: V,
    pub hand: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentRef {
    Record {
        key: String,
        bytes: u64,
        digest: Digest,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ModelOut<V> {
    pub turn: String,
    pub response: V,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<ContentRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_to_first_event_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_to_first_output_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub replayed: bool,
}

const fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentTarget<V> {
    ToolUse(BlockRef),
    Nested { parent: String, input: V },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Intent<V> {
    pub turn: Option<String>,
    pub call_id: String,
    pub tool: String,
    pub target: IntentTarget<V>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cell: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EffectResult<V> {
    pub call_id: String,
    pub output: V,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_result: Option<Arc<RawValue>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision<D> {
    Time { unix_millis: u64 },
    Id { id: String },
    Route { model: String },
    Host { key: String, value: Box<RawValue> },
    Backend(D),
}

pub struct MarkerFormat {
    pub family: &'static str,
    pub version: u8,
    pub release: Option<&'static str>,
    pub written: bool,
}

pub const MARKER_FORMATS: [MarkerFormat; 2] = [
    MarkerFormat {
        family: "context_notice",
        version: 1,
        release: None,
        written: false,
    },
    MarkerFormat {
        family: "run_config",
        version: 1,
        release: None,
        written: false,
    },
];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Marker {
    Status {
        turn: String,
        status: TurnStatus,
    },
    Recovery {
        turn: String,
        attempt: u64,
        at: Option<u64>,
    },
    Fence {
        owner: String,
    },
    Floor {
        seq: u64,
    },
    Wake {
        key: String,
        generation: u64,
        armed: bool,
    },
    Hold {
        key: String,
        held: bool,
    },
    ContextNotice {
        turn: String,
        role: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_model_call_index: Option<u64>,
    },
    RunConfig {
        turn: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orchestration: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transport: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        websocket_url: Option<String>,
    },
    Blob {
        digest: Digest,
        bytes: u64,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Fact<V, D> {
    Base(Base<V>),
    Input(Input<V>),
    ModelOut(ModelOut<V>),
    Intent(Intent<V>),
    EffectResult(EffectResult<V>),
    Decision(Decision<D>),
    Marker(Marker),
}

pub type StoredFact = Fact<Value, Box<RawValue>>;
pub type OwnedFact<D> = Fact<Box<RawValue>, D>;
pub type Seen<'a, D> = Fact<&'a RawValue, &'a D>;

impl<V, D> Fact<V, D> {
    pub fn try_map<'a, W, E, X>(
        &'a self,
        mut value: impl FnMut(&'a V) -> Result<W, X>,
        decision: impl FnOnce(&'a D) -> Result<E, X>,
    ) -> Result<Fact<W, E>, X> {
        Ok(match self {
            Self::Base(b) => Fact::Base(Base {
                state: b.state.clone(),
                revision: b.revision,
                checkpoint: value(&b.checkpoint)?,
            }),
            Self::Input(i) => Fact::Input(Input {
                turn: i.turn.clone(),
                kind: i.kind.clone(),
                value: value(&i.value)?,
                metadata: value(&i.metadata)?,
                hand: i.hand.clone(),
                first: i.first,
                session_id: i.session_id.clone(),
                item_id: i.item_id.clone(),
            }),
            Self::ModelOut(o) => Fact::ModelOut(ModelOut {
                turn: o.turn.clone(),
                response: value(&o.response)?,
                content: (!crate::sim::mutated(crate::sim::Mutation::ContentRefDropped))
                    .then(|| o.content.clone())
                    .flatten(),
                duration_ns: o.duration_ns,
                attempt: o.attempt.clone(),
                time_to_first_event_ns: o.time_to_first_event_ns,
                time_to_first_output_ns: o.time_to_first_output_ns,
                replayed: o.replayed,
            }),
            Self::Intent(i) => Fact::Intent(Intent {
                turn: i.turn.clone(),
                call_id: i.call_id.clone(),
                tool: i.tool.clone(),
                target: match &i.target {
                    IntentTarget::ToolUse(b) => IntentTarget::ToolUse(*b),
                    IntentTarget::Nested { parent, input } => IntentTarget::Nested {
                        parent: parent.clone(),
                        input: value(input)?,
                    },
                },
                cell: i.cell,
            }),
            Self::EffectResult(r) => Fact::EffectResult(EffectResult {
                call_id: r.call_id.clone(),
                output: value(&r.output)?,
                duration_ns: r.duration_ns,
                status: r.status.clone(),
                tool: r.tool.clone(),
                structured_result: r.structured_result.clone(),
            }),
            Self::Decision(d) => Fact::Decision(match d {
                Decision::Time { unix_millis } => Decision::Time {
                    unix_millis: *unix_millis,
                },
                Decision::Id { id } => Decision::Id { id: id.clone() },
                Decision::Route { model } => Decision::Route {
                    model: model.clone(),
                },
                Decision::Host { key, value } => Decision::Host {
                    key: key.clone(),
                    value: value.clone(),
                },
                Decision::Backend(b) => Decision::Backend(decision(b)?),
            }),
            Self::Marker(m) => Fact::Marker(m.clone()),
        })
    }
}

impl<D> OwnedFact<D> {
    #[must_use]
    pub fn seen(&self) -> Seen<'_, D> {
        let Ok(seen) = self.try_map::<_, _, std::convert::Infallible>(|v| Ok(&**v), Ok);
        seen
    }
}

#[derive(Debug)]
pub enum FoldError {
    Rejected { seq: u64, reason: String },
    Decode { seq: u64, reason: String },
    UnknownBlob { seq: u64, blob: BlobRef },
    MissingBlob { digest: Digest },
    CorruptBlob { digest: Digest },
    OutOfOrder { seq: u64, after: u64 },
    Encode(String),
    Sink(StoreError),
}

impl fmt::Display for FoldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected { seq, reason } => write!(f, "fact {seq} does not fold: {reason}"),
            Self::Decode { seq, reason } => write!(f, "fact {seq} is invalid: {reason}"),
            Self::UnknownBlob { seq, blob } => {
                write!(
                    f,
                    "fact {seq} names blob {} that the log never interned",
                    blob.index()
                )
            }
            Self::MissingBlob { digest } => write!(f, "blob {} is missing", digest.key()),
            Self::CorruptBlob { digest } => {
                write!(
                    f,
                    "blob {} does not hold the value its digest names",
                    digest.key()
                )
            }
            Self::OutOfOrder { seq, after } => write!(f, "fact {seq} arrived after fact {after}"),
            Self::Encode(r) => write!(f, "fact or folded state does not encode: {r}"),
            Self::Sink(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for FoldError {}

impl From<FoldError> for StoreError {
    fn from(error: FoldError) -> Self {
        match error {
            FoldError::Sink(e) => e,
            FoldError::Encode(r) => Self::NotCommitted(r),
            other => Self::Backend(other.to_string()),
        }
    }
}

pub trait DurableFold: Default + Serialize + DeserializeOwned {
    const FAMILY: &'static str;
    const FORMAT: u32;
    type Decision: Serialize + DeserializeOwned;

    fn apply(&mut self, seq: u64, fact: Seen<'_, Self::Decision>) -> Result<(), FoldError>;

    fn replay_step(
        &mut self,
        seq: u64,
        fact: Seen<'_, Self::Decision>,
        _pending: &mut Option<(String, FoldError)>,
    ) -> Result<(), FoldError> {
        self.apply(seq, fact)
    }

    fn request(&self) -> Result<Vec<u8>, FoldError>;

    fn pack(&self) -> Result<Option<Vec<u8>>, FoldError> {
        Ok(None)
    }

    fn unpack(seq: u64, _packed: &[u8]) -> Result<Self, FoldError> {
        Err(FoldError::Decode {
            seq,
            reason: format!("a {} fold keeps no packed state", Self::FAMILY),
        })
    }

    fn unpack_from(seq: u64, packed: &mut dyn PackRead) -> Result<Self, FoldError> {
        let bytes = packed.read_vec(packed.remaining())?;
        Self::unpack(seq, &bytes)
    }

    fn prepare_replay(&mut self, _facts: &[(u64, StoredFact)]) {}
    fn finish_replay(&mut self) {}
}

pub trait FactSink {
    fn next(&self) -> u64;
    fn put_blob(&mut self, digest: &Digest, json: &RawValue) -> Result<(), FoldError>;
    fn put_interned(&mut self, _digest: &Digest, _json: &RawValue) -> Result<(), FoldError> {
        Ok(())
    }
    fn append(&mut self, fact: StoredFact) -> Result<u64, FoldError>;
    fn cache_due(&self) -> bool {
        false
    }
    fn cache(&mut self, _snapshot: &Snapshot) -> Result<Vec<(u64, StoredFact)>, FoldError> {
        Ok(Vec::new())
    }
    fn values(&self) -> Option<&Values> {
        None
    }
}

const VALUES_PAGE: usize = 512;

#[derive(Default)]
pub struct Values {
    pages: Vec<Arc<[Digest]>>,
    tail: Vec<Digest>,
    known: OnceLock<Known>,
}

#[derive(Default)]
struct Known {
    slots: Vec<u32>,
    held: usize,
}

impl Known {
    fn rebuild(&mut self, values: &Values, through: usize) {
        self.slots = vec![0; (through * 2).max(64).next_power_of_two()];
        self.held = 0;
        for (i, d) in values.iter().take(through).enumerate() {
            self.place(d, blob_index(i), values);
        }
    }

    fn find(&self, digest: &Digest, values: &Values) -> Result<usize, usize> {
        let mask = self.slots.len() - 1;
        let head = u64::from_le_bytes(digest.as_bytes()[..8].try_into().unwrap()) as usize;
        let mut at = head & mask;
        loop {
            match self.slots[at] {
                0 => return Err(at),
                held if values.digest(BlobRef(held - 1)) == Some(digest) => return Ok(at),
                _ => at = (at + 1) & mask,
            }
        }
    }

    fn place(&mut self, digest: &Digest, index: u32, values: &Values) {
        match self.find(digest, values) {
            Ok(at) => self.slots[at] = index + 1,
            Err(at) => {
                self.slots[at] = index + 1;
                self.held += 1;
            }
        }
    }

    fn insert(&mut self, digest: &Digest, index: u32, values: &Values) {
        if (self.held + 1) * 4 > self.slots.len() * 3 {
            self.rebuild(values, index as usize);
        }
        self.place(digest, index, values);
    }
}

impl Clone for Values {
    fn clone(&self) -> Self {
        Self {
            pages: self.pages.clone(),
            tail: self.tail.clone(),
            known: OnceLock::new(),
        }
    }
}

impl fmt::Debug for Values {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl Serialize for Values {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.iter())
    }
}

impl<'de> Deserialize<'de> for Values {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Vec::<Digest>::deserialize(d).map(Self::of)
    }
}

impl FromIterator<Digest> for Values {
    fn from_iter<I: IntoIterator<Item = Digest>>(digests: I) -> Self {
        let mut values = Self::default();
        for d in digests {
            values.push(d);
        }
        values
    }
}

impl Values {
    #[must_use]
    pub fn of(digests: Vec<Digest>) -> Self {
        digests.into_iter().collect()
    }

    #[must_use]
    pub fn digest(&self, blob: BlobRef) -> Option<&Digest> {
        let idx = blob.0 as usize;
        match self.pages.get(idx / VALUES_PAGE) {
            Some(page) => page.get(idx % VALUES_PAGE),
            None => self.tail.get(idx - self.pages.len() * VALUES_PAGE),
        }
    }

    #[must_use]
    pub fn blob(&self, digest: &Digest) -> Option<BlobRef> {
        let known = self.known.get_or_init(|| {
            let mut k = Known::default();
            k.rebuild(self, self.len());
            k
        });
        known
            .find(digest, self)
            .ok()
            .map(|at| BlobRef(known.slots[at] - 1))
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.pages.len() * VALUES_PAGE + self.tail.len()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Digest> + '_ {
        self.pages.iter().flat_map(|p| p.iter()).chain(&self.tail)
    }

    pub fn range(&self, range: Range<usize>) -> impl Iterator<Item = &Digest> + '_ {
        range.map_while(|i| self.digest(BlobRef(blob_index(i))))
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.pages.is_empty() && self.tail.is_empty()
    }

    pub fn caught_up(&mut self, seq: u64, log: &Self) -> Result<(), FoldError> {
        let held = self.len();
        let last = held.checked_sub(1).map(|l| BlobRef(blob_index(l)));
        if log.len() < held || last.is_some_and(|l| log.digest(l) != self.digest(l)) {
            return Err(FoldError::Decode {
                seq,
                reason: format!(
                    "a fold of {held} blobs is not a prefix of the log's {}",
                    log.len()
                ),
            });
        }
        for d in log.range(held..log.len()) {
            self.intern(*d);
        }
        Ok(())
    }

    fn push(&mut self, digest: Digest) {
        if self.tail.capacity() == 0 {
            self.tail.reserve_exact(VALUES_PAGE);
        }
        self.tail.push(digest);
        if self.tail.len() == VALUES_PAGE {
            self.pages.push(Arc::from(mem::take(&mut self.tail)));
        }
    }

    fn intern(&mut self, digest: Digest) -> (BlobRef, bool) {
        if let Some(blob) = self.blob(&digest) {
            return (blob, false);
        }
        let blob = BlobRef(blob_index(self.len()));
        let mut known = self.known.take().unwrap_or_default();
        self.push(digest);
        known.insert(&digest, blob.0, self);
        self.known = OnceLock::from(known);
        (blob, true)
    }

    pub fn observe(&mut self, seq: u64, fact: &StoredFact) -> Result<(), FoldError> {
        if let Fact::Marker(Marker::Blob { digest, .. }) = fact
            && !self.intern(*digest).1
        {
            return Err(FoldError::Decode {
                seq,
                reason: format!("blob {} is interned twice", digest.key()),
            });
        }
        Ok(())
    }
}

fn blob_index(index: usize) -> u32 {
    u32::try_from(index).expect("a log interns fewer blobs than u32 counts")
}

pub fn referenced<'a>(facts: impl IntoIterator<Item = &'a StoredFact>) -> Vec<Digest> {
    facts
        .into_iter()
        .filter_map(|f| match f {
            Fact::Marker(Marker::Blob { digest, .. }) => Some(*digest),
            _ => None,
        })
        .collect()
}

pub trait PackSource: Send + Sync {
    fn packed_len(&self) -> u64;

    fn pack_into(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError>;

    fn reader(&self) -> Result<Box<dyn PackRead + '_>, FoldError> {
        let mut bytes = Vec::with_capacity(usize::try_from(self.packed_len()).unwrap_or(0));
        self.pack_into(&mut |c| {
            bytes.extend_from_slice(c);
            Ok(())
        })?;
        Ok(Box::new(OwnedRead { bytes, at: 0 }))
    }

    fn split(&self) -> Result<Option<Split>, FoldError> {
        Ok(None)
    }
}

pub trait SectionSource: Send + Sync {
    fn section_len(&self) -> u64;

    fn appended_from(&self) -> Option<u64> {
        None
    }

    fn regions(&self) -> Vec<(u64, Option<u64>)> {
        self.appended_from()
            .map(|s| vec![(s, None)])
            .unwrap_or_default()
    }

    fn write_section(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError>;
}

impl SectionSource for Vec<u8> {
    fn section_len(&self) -> u64 {
        self.len() as u64
    }
    fn write_section(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError> {
        write(self)
    }
}

impl SectionSource for Arc<[u8]> {
    fn section_len(&self) -> u64 {
        self.len() as u64
    }
    fn write_section(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError> {
        write(self)
    }
}

impl SectionSource for nanocode_sync::SectionBytes {
    fn section_len(&self) -> u64 {
        self.len() as u64
    }
    fn write_section(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError> {
        match self {
            Self::Whole(bytes) => write(bytes),
            Self::Paged(pages) => pages.each(write, || {
                FoldError::Encode("a paged snapshot section lost a page".to_owned())
            }),
        }
    }
}

#[derive(Clone, Default)]
pub struct Split {
    pub head: Vec<u8>,
    pub sections: Vec<(u8, Arc<dyn SectionSource>)>,
}

pub trait PackRead {
    fn remaining(&self) -> u64;
    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), FoldError>;

    fn section(&self, _kind: u8) -> Option<nanocode_sync::SectionBytes> {
        None
    }

    fn read_vec(&mut self, len: u64) -> Result<Vec<u8>, FoldError> {
        if len > self.remaining() {
            return Err(FoldError::Encode(format!(
                "a packed read of {len} bytes passes the {} left",
                self.remaining()
            )));
        }
        let mut out = vec![0; usize::try_from(len).unwrap_or(usize::MAX)];
        self.read_exact(&mut out)?;
        Ok(out)
    }
}

impl PackRead for &[u8] {
    fn remaining(&self) -> u64 {
        self.len() as u64
    }

    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), FoldError> {
        let Some((now, rest)) = self.split_at_checked(out.len()) else {
            return Err(FoldError::Encode(format!(
                "a packed read of {} bytes passes the {} left",
                out.len(),
                self.len()
            )));
        };
        out.copy_from_slice(now);
        *self = rest;
        Ok(())
    }
}

struct OwnedRead {
    bytes: Vec<u8>,
    at: usize,
}

impl PackRead for OwnedRead {
    fn remaining(&self) -> u64 {
        (self.bytes.len() - self.at) as u64
    }

    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), FoldError> {
        let mut rest = &self.bytes[self.at..];
        rest.read_exact(out)?;
        self.at += out.len();
        Ok(())
    }
}

#[derive(Clone)]
pub enum Packed {
    Bytes(Vec<u8>),
    Deferred(Arc<dyn PackSource>),
}

impl Packed {
    #[must_use]
    pub fn len(&self) -> u64 {
        match self {
            Self::Bytes(b) => b.len() as u64,
            Self::Deferred(s) => s.packed_len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn write_into(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError> {
        match self {
            Self::Bytes(b) => write(b),
            Self::Deferred(src) => {
                let mut written = 0_u64;
                src.pack_into(&mut |b| {
                    written += b.len() as u64;
                    write(b)
                })?;
                if written != src.packed_len() {
                    return Err(FoldError::Encode(format!(
                        "a deferred pack wrote {written} bytes of the {} it measured",
                        src.packed_len()
                    )));
                }
                Ok(())
            }
        }
    }

    pub fn into_bytes(self) -> Result<Vec<u8>, FoldError> {
        match self {
            Self::Bytes(b) => Ok(b),
            Self::Deferred(_) => {
                let mut bytes = Vec::with_capacity(usize::try_from(self.len()).unwrap_or(0));
                self.write_into(&mut |c| {
                    bytes.extend_from_slice(c);
                    Ok(())
                })?;
                Ok(bytes)
            }
        }
    }
}

impl fmt::Debug for Packed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bytes(b) => f.debug_tuple("Bytes").field(&b.len()).finish(),
            Self::Deferred(s) => f.debug_tuple("Deferred").field(&s.packed_len()).finish(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Snapshot {
    pub family: String,
    pub format: u32,
    pub seq: u64,
    pub applied: u64,
    pub values: Values,
    pub state: Box<RawValue>,
    #[serde(skip)]
    pub packed: Option<Packed>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Start {
    Empty,
    Snapshot { seq: u64 },
    Replayed { stale: Option<u32> },
}

#[derive(Debug)]
pub enum Divergence {
    State {
        seq: u64,
        live: String,
        folded: String,
    },
    Request {
        seq: u64,
        live: Vec<u8>,
        folded: Vec<u8>,
    },
}

impl fmt::Display for Divergence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State { seq, .. } => {
                write!(
                    f,
                    "live state at fact {seq} differs from the fold of its log"
                )
            }
            Self::Request { seq, .. } => write!(
                f,
                "live next request at fact {seq} differs from the one the fold of its log builds"
            ),
        }
    }
}

pub struct Folded<F: DurableFold> {
    state: F,
    seq: u64,
    applied: u64,
    values: Values,
}

impl<F: DurableFold> Default for Folded<F> {
    fn default() -> Self {
        Self {
            state: F::default(),
            seq: 0,
            applied: 0,
            values: Values::default(),
        }
    }
}

impl<F: DurableFold + Clone> Clone for Folded<F> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            seq: self.seq,
            applied: self.applied,
            values: self.values.clone(),
        }
    }
}

impl<F: DurableFold> Folded<F> {
    #[must_use]
    pub const fn state(&self) -> &F {
        &self.state
    }

    pub const fn state_mut(&mut self) -> &mut F {
        &mut self.state
    }

    #[must_use]
    pub const fn seq(&self) -> u64 {
        self.seq
    }

    #[must_use]
    pub const fn applied(&self) -> u64 {
        self.applied
    }

    #[must_use]
    pub const fn values(&self) -> &Values {
        &self.values
    }

    pub fn request(&self) -> Result<Vec<u8>, FoldError> {
        self.state.request()
    }

    #[must_use]
    pub fn over(values: Values) -> Self {
        Self {
            state: F::default(),
            seq: 0,
            applied: 0,
            values,
        }
    }

    #[must_use]
    pub fn indexed_through(mut self, head: u64, values: &Values) -> Result<Self, FoldError> {
        assert!(head >= self.seq);
        self.values.caught_up(head, values)?;
        self.seq = head;
        Ok(self)
    }

    pub fn seen_through(mut self, head: u64) -> Self {
        assert!(head >= self.seq);
        self.seq = head;
        self
    }

    fn replay_all<'b>(
        &mut self,
        facts: &[(u64, StoredFact)],
        blob: impl Fn(&Digest) -> Result<&'b RawValue, FoldError>,
        start: Option<&mut Start>,
    ) -> Result<(), FoldError> {
        let mut start = start;
        self.state.prepare_replay(facts);
        let outcome = (|| {
            let mut pending = None;
            for (seq, fact) in facts {
                if pending.is_none()
                    && *seq <= self.seq
                    && start
                        .as_deref()
                        .is_some_and(|s| matches!(s, Start::Snapshot { .. }))
                {
                    continue;
                }
                self.replay(*seq, fact, &blob, &mut pending)?;
                if let Some(s) = start.as_deref_mut()
                    && *s == Start::Empty
                {
                    *s = Start::Replayed { stale: None };
                }
            }
            if let Some((_, error)) = pending
                && (start.is_none()
                    || !crate::sim::mutated(crate::sim::Mutation::ArchivalPendingForgotten))
            {
                return Err(error);
            }
            Ok(())
        })();
        self.state.finish_replay();
        outcome
    }

    pub fn open<'b>(
        snapshot: Option<Snapshot>,
        facts: impl IntoIterator<Item = (u64, StoredFact)>,
        blob: impl Fn(&Digest) -> Result<&'b RawValue, FoldError>,
    ) -> Result<(Self, Start), FoldError> {
        let (mut folded, mut start) = Self::start(snapshot)?;
        let facts: Vec<_> = facts.into_iter().collect();
        folded.replay_all(&facts, blob, Some(&mut start))?;
        Ok((folded, start))
    }

    fn start(snapshot: Option<Snapshot>) -> Result<(Self, Start), FoldError> {
        let Some(snap) = snapshot else {
            return Ok((Self::default(), Start::Empty));
        };
        if snap.family != F::FAMILY || snap.format != F::FORMAT {
            return Ok((
                Self::default(),
                Start::Replayed {
                    stale: Some(snap.format),
                },
            ));
        }
        let state = match snap.packed {
            Some(Packed::Bytes(packed)) => F::unpack(snap.seq, &packed)?,
            Some(Packed::Deferred(source)) => {
                let mut reader = source.reader()?;
                let state = F::unpack_from(snap.seq, &mut *reader)?;
                if reader.remaining() != 0 {
                    return Err(FoldError::Decode {
                        seq: snap.seq,
                        reason: format!(
                            "a packed {} fold leaves {} bytes unread",
                            F::FAMILY,
                            reader.remaining()
                        ),
                    });
                }
                state
            }
            None => serde_json::from_str(snap.state.get()).map_err(|e| FoldError::Decode {
                seq: snap.seq,
                reason: format!("snapshot does not decode: {e}"),
            })?,
        };
        let seq = snap.seq;
        Ok((
            Self {
                state,
                seq,
                applied: snap.applied,
                values: snap.values,
            },
            Start::Snapshot { seq },
        ))
    }

    fn replay<'b>(
        &mut self,
        seq: u64,
        fact: &StoredFact,
        blob: &impl Fn(&Digest) -> Result<&'b RawValue, FoldError>,
        pending: &mut Option<(String, FoldError)>,
    ) -> Result<(), FoldError> {
        if seq <= self.seq {
            return Err(FoldError::OutOfOrder {
                seq,
                after: self.seq,
            });
        }
        if seq != self.seq + 1
            && let Some((_, error)) = pending.take()
        {
            return Err(error);
        }
        self.values.observe(seq, fact)?;
        self.seq = seq;
        if matches!(fact, Fact::Marker(Marker::Blob { .. })) {
            return Ok(());
        }
        let values = &self.values;
        let decoded: Fact<&RawValue, F::Decision> = fact.try_map(
            |v| match v {
                Value::Inline(json) => Ok(&**json),
                Value::Blob(r) => blob(
                    values
                        .digest(*r)
                        .ok_or(FoldError::UnknownBlob { seq, blob: *r })?,
                ),
            },
            |d| {
                serde_json::from_str(d.get()).map_err(|e| FoldError::Decode {
                    seq,
                    reason: format!("{} decision does not decode: {e}", F::FAMILY),
                })
            },
        )?;
        let Ok(fact) = decoded.try_map::<_, _, std::convert::Infallible>(|v| Ok(*v), Ok);
        if matches!(fact, Fact::Base(_)) && self.applied > 0 {
            return Err(FoldError::Decode {
                seq,
                reason: format!("a base follows {} folded facts", self.applied),
            });
        }
        self.state.replay_step(seq, fact, pending)?;
        self.applied += 1;
        Ok(())
    }

    pub fn commit(
        mut self,
        sink: &mut (impl FactSink + ?Sized),
        fact: &OwnedFact<F::Decision>,
    ) -> Result<(Self, u64), FoldError> {
        let next = sink.next();
        assert!(next > self.seq);
        let (mut fresh, mut interned) = (Vec::new(), Vec::new());
        let values = &mut self.values;
        let stored: StoredFact = fact.try_map(
            |json| {
                if json.get().len() < VALUE_INLINE_BYTES {
                    return Ok(Value::Inline(json.clone()));
                }
                let digest = Digest::of(json.get().as_bytes());
                let (blob, new) = values.intern(digest);
                if new {
                    fresh.push((digest, &**json));
                } else {
                    interned.push((digest, &**json));
                }
                Ok(Value::Blob(blob))
            },
            |d| serde_json::value::to_raw_value(d).map_err(|e| FoldError::Encode(e.to_string())),
        )?;
        let seq = next + fresh.len() as u64;
        assert!(!matches!(fact, Fact::Base(_)) || self.applied == 0);
        self.state.apply(seq, fact.seen())?;
        self.applied += 1;
        for (digest, json) in &fresh {
            sink.put_blob(digest, json)?;
            sink.append(Fact::Marker(Marker::Blob {
                digest: *digest,
                bytes: json.get().len() as u64,
            }))?;
        }
        for (digest, json) in &interned {
            sink.put_interned(digest, json)?;
        }
        let written = sink.append(stored)?;
        assert_eq!(written, seq);
        self.seq = written;
        Ok((self, written))
    }

    pub fn cache(mut self, sink: &mut (impl FactSink + ?Sized)) -> Result<Self, FoldError> {
        for (seq, fact) in sink.cache(&self.snapshot()?)? {
            assert!(matches!(fact, Fact::Marker(Marker::Blob { .. })) && seq > self.seq);
            self.values.observe(seq, &fact)?;
            self.seq = seq;
        }
        Ok(self)
    }

    fn make_snapshot(&self, state: Box<RawValue>, packed: Option<Packed>) -> Snapshot {
        Snapshot {
            family: F::FAMILY.to_owned(),
            format: F::FORMAT,
            seq: self.seq,
            applied: self.applied,
            values: self.values.clone(),
            state,
            packed,
        }
    }

    pub fn snapshot(&self) -> Result<Snapshot, FoldError> {
        let state = serde_json::value::to_raw_value(&self.state)
            .map_err(|e| FoldError::Encode(e.to_string()))?;
        Ok(self.make_snapshot(state, None))
    }

    pub fn packed(&self) -> Result<Snapshot, FoldError> {
        let Some(packed) = self.state.pack()? else {
            return self.snapshot();
        };
        assert!(!packed.is_empty());
        Ok(self.make_snapshot(RawValue::NULL.to_owned(), Some(Packed::Bytes(packed))))
    }

    #[must_use]
    pub fn packed_by(&self, source: Arc<dyn PackSource>) -> Snapshot {
        self.make_snapshot(RawValue::NULL.to_owned(), Some(Packed::Deferred(source)))
    }

    pub fn diverges<'b>(
        &self,
        facts: impl IntoIterator<Item = (u64, StoredFact)>,
        blob: impl Fn(&Digest) -> Result<&'b RawValue, FoldError>,
    ) -> Result<Option<Divergence>, FoldError> {
        let (folded, _) = Self::open(None, facts, blob)?;
        let enc = |e: serde_json::Error| FoldError::Encode(e.to_string());
        let (live, again) = (
            serde_json::to_string(&self.state).map_err(enc)?,
            serde_json::to_string(&folded.state).map_err(enc)?,
        );
        if live != again {
            return Ok(Some(Divergence::State {
                seq: self.seq,
                live,
                folded: again,
            }));
        }
        let (live, again) = (self.request()?, folded.request()?);
        Ok((live != again).then_some(Divergence::Request {
            seq: self.seq,
            live,
            folded: again,
        }))
    }
}

pub struct Replay {
    pub snapshot: Option<Snapshot>,
    pub facts: Vec<(u64, StoredFact)>,
    pub blobs: BTreeMap<Digest, Box<RawValue>>,
}

pub enum Opening {
    Replayed {
        replay: Replay,
        head: u64,
    },
    Indexed {
        replay: Replay,
        values: Values,
        head: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FactToolOutcome {
    Completed,
    Failed,
    Unknown,
}

#[derive(Clone, Debug)]
pub enum FactTranscriptItem {
    User(String),
    Reasoning(String),
    Assistant(String),
    Tool {
        call_id: String,
        name: String,
        arguments: String,
        parent_call_id: Option<String>,
    },
    ToolResult {
        call_id: String,
        output: String,
        outcome: FactToolOutcome,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FactTurnStatus {
    Completed,
    Failed,
    Cancelled,
    Pending,
}

#[derive(Clone, Debug)]
pub struct FactTurn {
    pub id: String,
    pub preview: Option<String>,
    pub status: FactTurnStatus,
    pub input: serde_json::Value,
}

#[derive(Clone, Debug)]
pub struct FactHistory {
    pub transcript: Vec<FactTranscriptItem>,
    pub turns: Vec<FactTurn>,
}

pub type Append = Box<dyn FnOnce(Replay, &mut dyn FactSink) -> Result<u64, FoldError> + Send>;

fn ready<'a, T: nanocode_platform::MaybeSend + 'a>(v: T) -> StoreFuture<'a, T> {
    Box::pin(std::future::ready(v))
}

pub trait FactLogs: Send + Sync {
    fn scoped(&self, state: &str, turns: bool) -> Arc<dyn FactLog>;
    fn described(
        &self,
        _state: String,
        _summary: StateSummary,
    ) -> StoreFuture<'_, Result<(), StoreError>> {
        ready(Ok(()))
    }
    fn history(
        &self,
        _state: String,
    ) -> StoreFuture<'_, Result<Option<serde_json::Value>, StoreError>> {
        ready(Ok(None))
    }
    fn typed_history(
        &self,
        _state: String,
    ) -> StoreFuture<'_, Result<Option<FactHistory>, StoreError>> {
        ready(Ok(None))
    }
    fn steer_read(
        &self,
        _state: String,
        _message_id: String,
    ) -> StoreFuture<'_, Result<Option<Option<bool>>, StoreError>> {
        ready(Ok(None))
    }
    fn answers_after(
        &self,
        _state: String,
        _request_id: String,
    ) -> StoreFuture<'_, Result<Option<Vec<(String, String)>>, StoreError>> {
        ready(Ok(None))
    }
}

pub trait FactLog: Send + Sync {
    fn replay(&self) -> StoreFuture<'_, Result<Replay, StoreError>>;

    fn replay_cached<'a>(
        &'a self,
        _family: &'a str,
        _format: u32,
    ) -> StoreFuture<'a, Result<Replay, StoreError>> {
        self.replay()
    }

    fn replay_head<'a>(
        &'a self,
        family: &'a str,
        format: u32,
    ) -> StoreFuture<'a, Result<(Replay, u64), StoreError>> {
        Box::pin(async move {
            let replay = self.replay_cached(family, format).await?;
            let fact = replay.facts.last().map_or(0, |(seq, _)| *seq);
            let snap = replay.snapshot.as_ref().map_or(0, |s| s.seq);
            Ok((replay, fact.max(snap)))
        })
    }

    fn opening<'a>(
        &'a self,
        family: &'a str,
        format: u32,
    ) -> StoreFuture<'a, Result<Opening, StoreError>> {
        Box::pin(async move {
            let (replay, head) = self.replay_head(family, format).await?;
            Ok(Opening::Replayed { replay, head })
        })
    }

    fn append(&self, after: u64, write: Append) -> StoreFuture<'_, Result<u64, StoreError>>;
    fn seal_initial(&self) -> StoreFuture<'_, Result<(), StoreError>> {
        ready(Ok(()))
    }
    fn pins_model_request(&self, _turn: &str) -> bool {
        false
    }
    fn pin(&self) -> StoreFuture<'_, Result<(), StoreError>> {
        ready(Ok(()))
    }
    fn logs_facts(&self) -> StoreFuture<'_, Result<bool, StoreError>> {
        ready(Ok(false))
    }
    fn content_refs(&self) -> bool {
        false
    }
    fn resend_turns(&self) -> Option<u64> {
        None
    }
    fn reconciles(&self) -> bool {
        false
    }
    fn holds<'a>(&'a self, _input: &'a InputKind) -> StoreFuture<'a, Result<bool, StoreError>> {
        ready(Ok(false))
    }
    fn remembers(&self) -> bool {
        false
    }
    fn remember(&self, _snapshot: Snapshot) {}
    fn persists(&self) -> bool {
        false
    }
    fn persist(&self, _snapshot: Snapshot) -> StoreFuture<'_, Result<(), StoreError>> {
        ready(Ok(()))
    }
    fn snapshot_due(&self, _gates: u64, _bytes: u64) -> StoreFuture<'_, Result<bool, StoreError>> {
        ready(Ok(false))
    }
    fn snapshot_budget(&self) -> StoreFuture<'_, Result<Option<u64>, StoreError>> {
        ready(Ok(None))
    }
}

fn blob_lookup<'a>(
    blobs: &'a BTreeMap<Digest, Box<RawValue>>,
) -> impl Fn(&Digest) -> Result<&'a RawValue, FoldError> {
    move |d| {
        blobs
            .get(d)
            .map(|j| &**j)
            .ok_or(FoldError::MissingBlob { digest: *d })
    }
}

fn caught_up<F: DurableFold>(
    mut folded: Folded<F>,
    unseen: Replay,
) -> Result<Folded<F>, FoldError> {
    assert!(unseen.snapshot.is_none());
    assert!(unseen.facts.iter().all(|(seq, _)| *seq > folded.seq()));
    folded.replay_all(&unseen.facts, blob_lookup(&unseen.blobs), None)?;
    Ok(folded)
}

pub async fn fold_facts<F: DurableFold>(log: &dyn FactLog) -> Result<Folded<F>, StoreError> {
    let (folded, head) = match opened::<F>(log).await? {
        (Err(FoldError::Decode { .. }), _, true) => {
            crate::sim::refused_snapshot();
            let (folded, head, _) = opened::<F>(log).await?;
            (folded.map_err(StoreError::from)?, head)
        }
        (folded, head, _) => (folded.map_err(StoreError::from)?, head),
    };
    if crate::sim::mutated(crate::sim::Mutation::FoldStopsAtOwnFact) {
        return Ok(folded);
    }
    Ok(folded.seen_through(head))
}

async fn opened<F: DurableFold>(
    log: &dyn FactLog,
) -> Result<(Result<Folded<F>, FoldError>, u64, bool), StoreError> {
    Ok(match log.opening(F::FAMILY, F::FORMAT).await? {
        Opening::Replayed { replay, head } => {
            let has_snap = replay.snapshot.is_some();
            let res = Folded::open(replay.snapshot, replay.facts, blob_lookup(&replay.blobs))
                .map(|(f, _)| f);
            (res, head, has_snap)
        }
        Opening::Indexed {
            replay,
            values,
            head,
        } => {
            let has_snap = replay.snapshot.is_some();
            assert!(
                replay
                    .facts
                    .iter()
                    .all(|(_, f)| !matches!(f, Fact::Marker(Marker::Blob { .. })))
            );
            let res = match replay.snapshot {
                Some(snap) => Folded::open(
                    Some(Snapshot { values, ..snap }),
                    [],
                    blob_lookup(&BTreeMap::new()),
                )
                .map(|(f, _)| f),
                None => Ok(Folded::over(values)),
            }
            .and_then(|start| {
                caught_up(
                    start,
                    Replay {
                        snapshot: None,
                        facts: replay.facts,
                        blobs: replay.blobs,
                    },
                )
            });
            (res, head, has_snap)
        }
    })
}

pub async fn commit_fact<F>(
    log: &dyn FactLog,
    folded: Folded<F>,
    fact: OwnedFact<F::Decision>,
) -> Result<(Folded<F>, u64), StoreError>
where
    F: DurableFold + Send + 'static,
    F::Decision: Send + 'static,
{
    let (folded, seq) = commit_fact_with(log, folded, move |_| Ok(Some(fact))).await?;
    Ok((
        folded,
        seq.expect("a fact decided before the append commits"),
    ))
}

pub async fn commit_fact_with<F, D, P>(
    log: &dyn FactLog,
    folded: Folded<F>,
    decide: D,
) -> Result<(Folded<F>, Option<u64>), StoreError>
where
    F: DurableFold + Send + 'static,
    F::Decision: Send + 'static,
    D: FnOnce(&F) -> Result<Option<P>, FoldError> + Send + 'static,
    P: Borrow<OwnedFact<F::Decision>>,
{
    let (slot, mut committed) = nanocode_sync::oneshot::channel();
    let after = folded.seq();
    log.append(
        after,
        Box::new(move |unseen, sink| {
            let mut folded = caught_up(folded, unseen)?;
            if let Some(values) = sink.values() {
                folded = folded.indexed_through(sink.next() - 1, values)?;
            }
            let Some(fact) = decide(folded.state())? else {
                let seq = folded.seq();
                drop(slot.send((folded, None)));
                return Ok(seq);
            };
            let (mut folded, seq) = folded.commit(sink, fact.borrow())?;
            if sink.cache_due() {
                folded = folded.cache(sink)?;
            }
            drop(slot.send((folded, Some(seq))));
            Ok(seq)
        }),
    )
    .await?;
    Ok(committed
        .try_recv()
        .ok()
        .expect("an append that returned a seq committed its fold"))
}
