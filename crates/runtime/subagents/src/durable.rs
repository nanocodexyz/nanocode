use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::{self, Write as _},
    future::Future,
    io::{Error, ErrorKind, Result as IoResult},
    ops::Not,
    pin::Pin,
    sync::Arc,
};

use nanocode_agent_core::{
    AgentUsage, HarnessFamily, Lineage, Model, ModelSelection, Origin, ReasoningMode,
    SessionCheckpoint, SpawnOptions, Thinking,
    backend::{ChildJournalStore, DeferredJournal},
};
use nanocode_durability_core::EncodedPayload;
use nanocode_sync::{Atom, Map, OrdMap, OrdSet, Vector};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use serde_json::{Value, value::RawValue};

use super::{
    message::{MessageLog, MessageThreads},
    model::{AgentDescriptor, AgentId, AgentMessage, AgentStatus, MessageDisposition, MessageId},
    platform::spread,
    runtime::{
        ChildSession, Completion, ListedAgent, OutputContract, StoredRuntime, bounded_summary,
    },
};

type StoreFut<'a, T> = SubagentStoreFuture<'a, IoResult<T>>;
type Record = (Arc<str>, Arc<str>);
type LeafKey = (u64, Arc<str>);
type AgentRec = (AgentId, Arc<str>, AgentRecord);
type LeafRecords = (u64, usize, Vec<(AgentId, AgentRecord, Arc<str>, Arc<str>)>);
type MemoryRecords = HashMap<(String, String), Arc<str>>;

#[cfg(not(target_family = "wasm"))]
pub type SubagentStoreFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
#[cfg(target_family = "wasm")]
pub type SubagentStoreFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

pub trait SubagentStore: Send + Sync {
    fn pending_turn<'a>(&'a self, _id: &'a str) -> StoreFut<'a, Option<(String, Value)>> {
        Box::pin(async { Ok(None) })
    }
    fn cancelled_turns<'a>(&'a self, _id: &'a str, _ops: Vec<String>) -> StoreFut<'a, Vec<String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn load<'a>(&'a self, root: &'a str) -> StoreFut<'a, Option<String>>;
    fn save<'a>(&'a self, root: &'a str, payload: String, records: Vec<Record>)
    -> StoreFut<'a, ()>;
    fn save_deferred<'a>(&'a self, _root: &'a str) -> StoreFut<'a, Option<DeferredJournal>> {
        Box::pin(async { Ok(None) })
    }
    fn record_session<'a>(&'a self, _root: &'a str, _cp: SessionCheckpoint) -> StoreFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn flush<'a>(&'a self, _root: &'a str) -> StoreFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn records_sessions(&self) -> bool {
        true
    }
    fn verifies_records(&self) -> bool {
        false
    }
    fn load_record<'a>(&'a self, root: &'a str, key: &'a str) -> StoreFut<'a, String>;
    fn load_records<'a>(&'a self, root: &'a str, keys: Vec<String>) -> StoreFut<'a, Vec<String>> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(keys.len());
            for key in &keys {
                out.push(self.load_record(root, key).await?);
            }
            Ok(out)
        })
    }
}

#[derive(Clone, Default)]
pub struct MemorySubagentStore {
    values: Arc<Atom<HashMap<String, Arc<str>>>>,
    sessions: Arc<Atom<HashMap<String, Arc<SessionCheckpoint>>>>,
    records: Arc<Atom<MemoryRecords>>,
}

impl MemorySubagentStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    #[must_use]
    pub fn session(&self, id: &str) -> Option<SessionCheckpoint> {
        self.sessions
            .read(|m| m.get(id).map(|s| SessionCheckpoint::clone(s)))
    }
    #[must_use]
    pub fn sessions(&self) -> Vec<String> {
        let mut ids: Vec<_> = self.sessions.read(|m| m.keys().cloned().collect());
        ids.sort();
        ids
    }
}

impl SubagentStore for MemorySubagentStore {
    fn load<'a>(&'a self, root: &'a str) -> StoreFut<'a, Option<String>> {
        Box::pin(async move { Ok(self.values.read(|m| m.get(root).map(|v| v.to_string()))) })
    }
    fn save<'a>(
        &'a self,
        root: &'a str,
        payload: String,
        records: Vec<Record>,
    ) -> StoreFut<'a, ()> {
        Box::pin(async move {
            let keyed: Vec<_> = records
                .into_iter()
                .map(|(k, v)| ((root.to_owned(), k.to_string()), v))
                .collect();
            self.records.update(|m| m.extend(keyed.iter().cloned()));
            let payload: Arc<str> = payload.into();
            self.values.update(|m| {
                m.insert(root.to_owned(), Arc::clone(&payload));
            });
            Ok(())
        })
    }
    fn record_session<'a>(&'a self, _root: &'a str, cp: SessionCheckpoint) -> StoreFut<'a, ()> {
        Box::pin(async move {
            let cp = Arc::new(cp);
            self.sessions.update(|m| {
                m.insert(cp.session_id().to_owned(), Arc::clone(&cp));
            });
            Ok(())
        })
    }
    fn load_record<'a>(&'a self, root: &'a str, key: &'a str) -> StoreFut<'a, String> {
        Box::pin(async move {
            self.records
                .read(|m| {
                    m.get(&(root.to_owned(), key.to_owned()))
                        .map(|v| v.to_string())
                })
                .ok_or_else(|| Error::other(format!("missing subagent checkpoint {key}")))
        })
    }
}

pub(super) const JOURNAL_VERSION: u32 = 10;
const STUB_JOURNAL_VERSION: u32 = 9;
pub(super) const FIELDS_JOURNAL_VERSION: u32 = 8;
const DELTA_JOURNAL_VERSION: u32 = 7;
pub(super) const TREE_JOURNAL_VERSION: u32 = 6;
pub(super) const LAZY_CHECKPOINT_VERSION: u32 = 3;
pub(super) const MIN_JOURNAL_VERSION: u32 = 1;
pub(super) const PAGE_MESSAGES: usize = 64;
const PAGE_AGENT_BITS: u32 = PAGE_MESSAGES.trailing_zeros();
const LEAF_AGENT_BITS: u32 = 4;
const DELTA_PAGE: usize = 16;
const RESUME_ARGUMENT_BYTES: usize = 512;
const RESUME_MESSAGE_BYTES: usize = 8 * 1024;

pub(super) const RESUME_MESSAGE: &str = "The sub-agent runtime restarted while your previous \
turn was running. Your conversation was restored from its latest committed checkpoint, and \
every step in your history completed. A tool call that was still running at the restart \
continues where it can: a result your history shows for it is its real result, and an exec \
cell that is still running says so with its cell ID, so wait on that cell rather than starting \
its work again. A call whose result your history doesn't show may or may not have taken \
effect: inspect the current workspace state where that matters, do not repeat side effects \
that already happened, and continue your delegated task from where your history ends. Submit \
a result only once the whole delegated task is complete.";

pub(super) fn leaf_agents(leaf: u64) -> impl Iterator<Item = AgentId> {
    let first = leaf << LEAF_AGENT_BITS;
    (first..=first | ((1 << LEAF_AGENT_BITS) - 1)).map(AgentId::new)
}
pub(super) const fn leaf_of(id: AgentId) -> u64 {
    id.get() >> LEAF_AGENT_BITS
}
pub(super) fn leaf_ids(leaf: u64) -> impl Iterator<Item = AgentId> {
    leaf_agents(leaf).filter(|id| id.get() != 0)
}
#[must_use]
pub fn checkpoint_key(json: &str) -> String {
    record_key(json.into()).to_string()
}
fn record_key(json: Arc<str>) -> Arc<str> {
    EncodedPayload::from_json(json).key().into()
}
fn key_matches(json: &str, key: &str) -> bool {
    EncodedPayload::from_json(json.into()).matches_key(key)
}
fn keyed(json: String) -> Record {
    let json: Arc<str> = json.into();
    (record_key(Arc::clone(&json)), json)
}
fn to_json<T: Serialize>(v: &T) -> IoResult<Arc<str>> {
    Ok(serde_json::to_string(v).map_err(Error::other)?.into())
}
fn from_json<T: DeserializeOwned>(s: &str, ctx: &str) -> IoResult<T> {
    serde_json::from_str(s).map_err(|e| Error::other(format!("{ctx}: {e}")))
}
fn str_keys<'a>(keys: impl IntoIterator<Item = &'a Arc<str>>) -> Vec<String> {
    keys.into_iter().map(|k| k.to_string()).collect()
}
fn opt_set<V: Clone>(m: &mut OrdMap<u64, V>, k: u64, v: Option<V>) {
    match v {
        Some(v) => m.insert(k, v),
        None => m.remove(&k),
    };
}

#[derive(Clone)]
pub(super) enum Payload {
    Unsaved(Arc<str>),
    Saving(Arc<str>),
    Stored,
}

#[derive(Clone)]
pub(super) struct JournalCheckpoint {
    pub(super) key: Arc<str>,
    pub(super) payload: Payload,
    pub(super) checkpoint: Option<Arc<SessionCheckpoint>>,
}

impl JournalCheckpoint {
    pub(super) fn encode(cp: SessionCheckpoint, retain: bool) -> IoResult<Self> {
        let (key, json) = encoded(&cp)?;
        Ok(Self {
            key,
            payload: Payload::Unsaved(json),
            checkpoint: retain.then(|| Arc::new(cp)),
        })
    }
    pub(super) fn stored(key: Arc<str>, cp: Option<SessionCheckpoint>) -> Self {
        Self {
            key,
            payload: Payload::Stored,
            checkpoint: cp.map(Arc::new),
        }
    }
    pub(super) const fn unsaved(&self) -> Option<&Arc<str>> {
        match &self.payload {
            Payload::Unsaved(j) => Some(j),
            _ => None,
        }
    }
    pub(super) const fn held(&self) -> Option<&Arc<str>> {
        match &self.payload {
            Payload::Unsaved(j) | Payload::Saving(j) => Some(j),
            Payload::Stored => None,
        }
    }
}

pub(super) fn encoded<T: Serialize>(v: &T) -> IoResult<Record> {
    let json = to_json(v)?;
    Ok((record_key(Arc::clone(&json)), json))
}

pub(super) async fn load_verified(
    store: &dyn SubagentStore,
    root: &str,
    key: &str,
) -> IoResult<String> {
    let json = store.load_record(root, key).await?;
    if !key_matches(&json, key) {
        return Err(Error::other(format!(
            "subagent journal record {key} does not match its content"
        )));
    }
    Ok(json)
}

pub(super) fn decode_checkpoint(json: &str, key: &str) -> IoResult<SessionCheckpoint> {
    if !key_matches(json, key) {
        return Err(Error::other(format!(
            "subagent checkpoint {key} does not match its record"
        )));
    }
    let cp: SessionCheckpoint = from_json(json, &format!("invalid subagent checkpoint {key}"))?;
    cp.validate().map_err(Error::other)?;
    Ok(cp)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LegacyCheckpointRecord {
    checkpoint: Option<Value>,
    native_checkpoint: Option<PersistedNative>,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct PersistedScope {
    pub(super) version: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) agents: Vec<PersistedAgent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) agent_records: Vec<(AgentId, Arc<str>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) agent_pages: Option<AgentPages>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) agent_leaves: Option<AgentPages>,
    #[serde(default)]
    pub(super) messages: PersistedMessages,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) deltas: Vec<Vec<Arc<str>>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeltaPage {
    deltas: Vec<Arc<str>>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct JournalDelta {
    agents: Vec<(u64, AgentRecord)>,
    patches: Vec<(u64, serde_json::Map<String, Value>)>,
    messages: Vec<Box<RawValue>>,
}

fn push_pairs(out: &mut String, items: &[(u64, Arc<str>)]) {
    for (i, (id, v)) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "[{id},{v}]");
    }
}
fn push_raw<'a>(out: &mut String, items: impl IntoIterator<Item = &'a Arc<str>>) {
    for (i, s) in items.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(s);
    }
}
fn agents_json(agents: &[(u64, Arc<str>)]) -> String {
    let mut json =
        String::with_capacity(16 + agents.iter().map(|(_, r)| r.len() + 24).sum::<usize>());
    json.push_str("{\"agents\":[");
    push_pairs(&mut json, agents);
    json.push(']');
    json
}
fn agent_leaf(agents: &[(u64, Arc<str>)]) -> Record {
    let mut json = agents_json(agents);
    json.push('}');
    keyed(json)
}
fn journal_delta(
    agents: &[(u64, Arc<str>)],
    patches: &[(u64, Arc<str>)],
    msgs: &[Arc<str>],
) -> Record {
    let mut json = agents_json(agents);
    if !patches.is_empty() {
        json.push_str(",\"patches\":[");
        push_pairs(&mut json, patches);
        json.push(']');
    }
    json.push_str(",\"messages\":[");
    push_raw(&mut json, msgs);
    json.push_str("]}");
    keyed(json)
}
fn message_leaf(msgs: &Vector<Arc<str>>) -> Record {
    let mut json = String::with_capacity(16 + msgs.iter().map(|m| m.len() + 1).sum::<usize>());
    json.push_str("{\"messages\":[");
    push_raw(&mut json, msgs);
    json.push_str("]}");
    keyed(json)
}

pub(super) enum Changed {
    Record(AgentRecord),
    Fields(serde_json::Map<String, Value>),
}

impl Changed {
    fn onto(self, stored: Option<&AgentRecord>) -> IoResult<AgentRecord> {
        let fields = match self {
            Self::Record(r) => return Ok(r),
            Self::Fields(f) => f,
        };
        let stored = stored.ok_or_else(|| {
            Error::other("a subagent journal delta changes fields of an unknown agent")
        })?;
        let Value::Object(mut obj) = serde_json::to_value(stored).map_err(Error::other)? else {
            return Err(Error::other("a subagent journal record is not an object"));
        };
        for (k, v) in fields {
            if v.is_null() {
                obj.remove(&k);
            } else {
                obj.insert(k, v);
            }
        }
        serde_json::from_value(Value::Object(obj)).map_err(Error::other)
    }
}

fn scan_str(b: &[u8], mut i: usize) -> usize {
    i += 1;
    while i < b.len() {
        if b[i] == b'\\' {
            i += 2;
            continue;
        }
        i += 1;
        if b[i - 1] == b'"' {
            break;
        }
    }
    i
}

fn json_fields(s: &str) -> Option<Vec<(&str, &str)>> {
    let b = s.as_bytes();
    if b.first() != Some(&b'{') || b.last() != Some(&b'}') {
        return None;
    }
    let (mut out, mut i, n) = (Vec::new(), 1, b.len() - 1);
    while i < n {
        if b[i] == b',' {
            i += 1;
        }
        if b.get(i) != Some(&b'"') {
            return None;
        }
        let ks = i + 1;
        i = scan_str(b, i);
        let ke = i - 1;
        if b.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        let vs = i;
        let mut d = 0usize;
        while i < n && (d > 0 || b[i] != b',') {
            match b[i] {
                b'"' => i = scan_str(b, i),
                b'{' | b'[' => {
                    d += 1;
                    i += 1;
                }
                b'}' | b']' => {
                    d = d.checked_sub(1)?;
                    i += 1;
                }
                _ => i += 1,
            }
        }
        out.push((s.get(ks..ke)?, s.get(vs..i)?));
    }
    Some(out)
}

fn changed_fields(stored: &str, json: &str) -> Option<Arc<str>> {
    let (stored, fields) = (json_fields(stored)?, json_fields(json)?);
    let mut out = String::from("{");
    let mut add = |k: &str, v: &str| {
        if out.len() > 1 {
            out.push(',');
        }
        let _ = write!(out, "\"{k}\":{v}");
    };
    for &(k, v) in &fields {
        if !stored.contains(&(k, v)) {
            add(k, v);
        }
    }
    for &(k, _) in &stored {
        if !fields.iter().any(|(f, _)| *f == k) {
            add(k, "null");
        }
    }
    out.push('}');
    (out.len() < json.len()).then(|| out.into())
}

pub(super) struct Deltas {
    pub(super) agents: Vec<(AgentId, Arc<str>, Changed)>,
    pub(super) messages: Vec<AgentMessage>,
}

pub(super) async fn load_deltas(
    store: &dyn SubagentStore,
    root: &str,
    mut levels: Vec<Vec<Arc<str>>>,
    stored: &mut JournalCache,
) -> IoResult<Deltas> {
    stored.deltas = levels.iter().map(|l| l.iter().cloned().collect()).collect();
    let mut keys = Vec::<Arc<str>>::new();
    while let Some(level) = levels.pop() {
        let pages = verified(store, root, str_keys(&keys)).await?;
        keys = Vec::with_capacity(pages.len() * DELTA_PAGE + level.len());
        for json in pages {
            let page: DeltaPage = from_json(&json, "invalid subagent journal delta page")?;
            keys.extend(page.deltas);
        }
        keys.extend(level);
    }
    let records = verified(store, root, str_keys(&keys)).await?;
    let mut deltas = Deltas {
        agents: Vec::new(),
        messages: Vec::new(),
    };
    for (key, json) in keys.into_iter().zip(records) {
        let ctx = format!("invalid subagent journal delta {key}");
        let delta: JournalDelta = from_json(&json, &ctx)?;
        stored.delta_bytes += json.len();
        let mut push = |id: u64, ch: Changed| {
            let id = AgentId::new(id);
            stored.unfolded.insert(id);
            deltas.agents.push((id, Arc::clone(&key), ch));
        };
        for (id, r) in delta.agents {
            push(id, Changed::Record(r));
        }
        for (id, f) in delta.patches {
            push(id, Changed::Fields(f));
        }
        for m in delta.messages {
            deltas.messages.push(from_json(m.get(), &ctx)?);
            stored.unfolded_messages.push_back(m.get().into());
        }
    }
    Ok(deltas)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AgentPages {
    height: u32,
    pages: Vec<LeafKey>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentPage {
    entries: Vec<LeafKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<(u64, LeafPending)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    stubs: Vec<LeafKey>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LeafPending {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) completions: Vec<(AgentId, u64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) unstarted: Vec<AgentId>,
}

impl LeafPending {
    fn is_empty(&self) -> bool {
        self.completions.is_empty() && self.unstarted.is_empty()
    }
    fn of(&self, leaf: u64) -> bool {
        !self.is_empty() && self.ids().all(|id| leaf_of(id) == leaf)
    }
    pub(super) fn ids(&self) -> impl Iterator<Item = AgentId> {
        self.completions
            .iter()
            .map(|(id, _)| *id)
            .chain(self.unstarted.iter().copied())
    }
}

impl AgentPages {
    pub(super) async fn agent_records(
        self,
        store: &dyn SubagentStore,
        root: &str,
    ) -> IoResult<Vec<(AgentId, Arc<str>)>> {
        let (entries, _) = self.tree(store, root).await?;
        Ok(entries
            .into_iter()
            .map(|(id, k)| (AgentId::new(id), k))
            .collect())
    }

    async fn tree(
        self,
        store: &dyn SubagentStore,
        root: &str,
    ) -> IoResult<(Vec<LeafKey>, AgentTree)> {
        let height = usize::try_from(self.height).map_err(Error::other)?;
        let mut tree = AgentTree {
            levels: vec![OrdMap::new(); height],
        };
        let mut entries = self.pages;
        for level in (0..height).rev() {
            let pages = verified(store, root, str_keys(entries.iter().map(|(_, k)| k))).await?;
            let mut below = Vec::with_capacity(pages.len() * PAGE_MESSAGES);
            for ((idx, key), json) in entries.into_iter().zip(pages) {
                let p: AgentPage = from_json(&json, "invalid subagent journal page")?;
                let bad = p
                    .entries
                    .iter()
                    .chain(&p.stubs)
                    .map(|(e, _)| e)
                    .chain(p.pending.iter().map(|(l, _)| l))
                    .any(|e| e >> PAGE_AGENT_BITS != idx);
                if bad {
                    return Err(Error::other(format!(
                        "subagent journal page {key} holds an entry of another page"
                    )));
                }
                let stubs: OrdMap<_, _> = p.stubs.into_iter().collect();
                if let Some((leaf, _)) = p
                    .pending
                    .iter()
                    .find(|(l, p)| !stubs.contains_key(l) || !p.of(*l))
                {
                    return Err(Error::other(format!(
                        "subagent journal page {key} holds pending agents of leaf {leaf} without its stub"
                    )));
                }
                let pending = p
                    .pending
                    .into_iter()
                    .map(|(l, v)| (l, Arc::new(v)))
                    .collect();
                let map = p.entries.iter().cloned().collect();
                tree.levels[level].insert(
                    idx,
                    TreePage {
                        entries: map,
                        pending,
                        stubs,
                        key: Some(key),
                    },
                );
                below.extend(p.entries);
            }
            entries = below;
        }
        Ok((entries, tree))
    }
}

#[derive(Clone, Default)]
struct TreePage {
    entries: OrdMap<u64, Arc<str>>,
    pending: OrdMap<u64, Arc<LeafPending>>,
    stubs: OrdMap<u64, Arc<str>>,
    key: Option<Arc<str>>,
}

#[derive(Clone, Default)]
struct AgentTree {
    levels: Vec<OrdMap<u64, TreePage>>,
}

impl AgentTree {
    fn get(&self, level: usize, idx: u64) -> Option<&Arc<str>> {
        self.levels
            .get(level)?
            .get(&(idx >> PAGE_AGENT_BITS))?
            .entries
            .get(&idx)
    }
    fn leaf_page(&self, leaf: u64) -> Option<&TreePage> {
        self.levels.first()?.get(&(leaf >> PAGE_AGENT_BITS))
    }
    fn stub(&self, leaf: u64) -> Option<&Arc<str>> {
        self.leaf_page(leaf)?.stubs.get(&leaf)
    }
    fn pending(&self, leaf: u64) -> Option<&Arc<LeafPending>> {
        self.leaf_page(leaf)?.pending.get(&leaf)
    }

    fn set_stub(&mut self, leaf: u64, stub: Option<Arc<str>>, pending: Option<Arc<LeafPending>>) {
        if self.stub(leaf) == stub.as_ref() && self.pending(leaf) == pending.as_ref() {
            return;
        }
        if self.levels.is_empty() {
            self.levels.push(OrdMap::new());
        }
        let p = self.levels[0].entry(leaf >> PAGE_AGENT_BITS).or_default();
        opt_set(&mut p.stubs, leaf, stub);
        opt_set(&mut p.pending, leaf, pending);
        p.key = None;
    }

    fn truncate(&mut self, mut keep: u64) {
        for pages in &mut self.levels {
            let kept = keep.div_ceil(1 << PAGE_AGENT_BITS);
            *pages = std::mem::take(pages).split(&kept).0;
            if let Some(last) = kept.checked_sub(1)
                && let Some(p) = pages.get_mut(&last)
            {
                let before = p.entries.len();
                p.entries = std::mem::take(&mut p.entries).split(&keep).0;
                if p.entries.len() != before {
                    p.key = None;
                }
            }
            keep = kept;
        }
        while self.levels.last().is_some_and(OrdMap::is_empty) {
            self.levels.pop();
        }
    }

    fn set(&mut self, level: usize, idx: u64, key: Arc<str>) {
        if self.levels.len() <= level {
            self.levels.resize_with(level + 1, OrdMap::new);
        }
        let p = self.levels[level]
            .entry(idx >> PAGE_AGENT_BITS)
            .or_default();
        if p.entries.get(&idx) != Some(&key) {
            p.entries.insert(idx, key);
            p.key = None;
        }
    }

    fn encode(&mut self, records: &mut Vec<Record>) -> IoResult<Option<AgentPages>> {
        let missing = || Error::other("subagent journal page was not encoded");
        let mut level = 0;
        while let Some(pages) = self.levels.get(level) {
            let top = self.levels.len() == level + 1;
            let dirty: Vec<u64> = pages
                .iter()
                .filter(|(_, p)| p.key.is_none())
                .map(|(&i, _)| i)
                .collect();
            for idx in dirty {
                let p = &self.levels[level][&idx];
                let page = AgentPage {
                    entries: p.entries.iter().map(|(&i, k)| (i, Arc::clone(k))).collect(),
                    pending: p
                        .pending
                        .iter()
                        .map(|(&l, v)| (l, LeafPending::clone(v)))
                        .collect(),
                    stubs: p.stubs.iter().map(|(&l, k)| (l, Arc::clone(k))).collect(),
                };
                let (key, json) = encoded(&page)?;
                records.push((Arc::clone(&key), json));
                if let Some(p) = self.levels[level].get_mut(&idx) {
                    p.key = Some(Arc::clone(&key));
                }
                if !top {
                    self.set(level + 1, idx, key);
                }
            }
            if top {
                let pages: Vec<_> = self.levels[level]
                    .iter()
                    .map(|(&i, p)| p.key.clone().map(|k| (i, k)).ok_or_else(missing))
                    .collect::<IoResult<_>>()?;
                if pages
                    .last()
                    .is_some_and(|(i, _)| *i >> PAGE_AGENT_BITS == 0)
                {
                    return Ok(Some(AgentPages {
                        height: u32::try_from(level + 1).map_err(Error::other)?,
                        pages,
                    }));
                }
                for (i, key) in pages {
                    self.set(level + 1, i, key);
                }
            }
            level += 1;
        }
        Ok(None)
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct PersistedMessages {
    pub(super) next_message_id: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) records: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tail: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) leaves: Option<AgentPages>,
    pub(super) pending: Vec<MessageId>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MessagePage {
    previous: Option<Arc<str>>,
    messages: Vec<Arc<str>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageLeaf {
    messages: Vec<Box<RawValue>>,
}

impl PersistedMessages {
    pub(super) async fn hydrate(
        self,
        store: &dyn SubagentStore,
        root: &str,
        appended: Vec<AgentMessage>,
        stored: &mut JournalCache,
    ) -> IoResult<MessageThreads> {
        let mut restored = Vec::new();
        if let Some(leaves) = self.leaves {
            let (leaves, tree) = leaves.tree(store, root).await?;
            stored.messages = tree;
            for json in verified(store, root, str_keys(leaves.iter().map(|(_, k)| k))).await? {
                let leaf: MessageLeaf = from_json(&json, "invalid subagent message leaf")?;
                stored.folds_all |= !stored.message_tail.is_empty();
                if leaf.messages.len() < PAGE_MESSAGES {
                    stored.message_tail =
                        leaf.messages.iter().map(|m| Arc::from(m.get())).collect();
                }
                for m in leaf.messages {
                    restored.push(from_json(m.get(), "invalid subagent message leaf")?);
                }
            }
        }
        stored.folds_all |= !self.records.is_empty() || self.tail.is_some();
        let (mut keys, mut pages, mut next) = (self.records, Vec::new(), self.tail);
        while let Some(key) = next {
            let page: MessagePage = serde_json::from_str(&load_verified(store, root, &key).await?)
                .map_err(Error::other)?;
            next = page.previous;
            pages.push(page.messages);
        }
        keys.extend(pages.into_iter().rev().flatten().map(|k| k.to_string()));
        for json in verified(store, root, keys).await? {
            restored.push(serde_json::from_str(&json).map_err(Error::other)?);
        }
        restored.extend(appended);
        stored.logged_ids = restored.iter().map(|m| m.id).collect();
        let threads = MessageThreads::restore(self.next_message_id, restored, self.pending)?;
        stored.logged = threads.logged(&stored.logged_ids);
        Ok(threads)
    }
}

#[derive(Clone)]
pub(super) struct JournalCache {
    full: bool,
    folds_all: bool,
    dirty: BTreeSet<AgentId>,
    agents: Map<AgentId, CachedAgent>,
    tree: AgentTree,
    messages: AgentTree,
    logged_ids: Vector<MessageId>,
    message_tail: Vector<Arc<str>>,
    logged: Option<MessageLog>,
    unfolded: OrdSet<AgentId>,
    unfolded_messages: Vector<Arc<str>>,
    deltas: Vec<Vector<Arc<str>>>,
    delta_bytes: usize,
    leaf_bytes: OrdMap<u64, usize>,
    folded_bytes: usize,
    settled: BTreeSet<u64>,
    version: u32,
}

impl Default for JournalCache {
    fn default() -> Self {
        Self {
            full: true,
            folds_all: false,
            dirty: BTreeSet::new(),
            agents: Map::new(),
            tree: AgentTree::default(),
            messages: AgentTree::default(),
            logged_ids: Vector::new(),
            message_tail: Vector::new(),
            logged: None,
            unfolded: OrdSet::new(),
            unfolded_messages: Vector::new(),
            deltas: Vec::new(),
            delta_bytes: 0,
            leaf_bytes: OrdMap::new(),
            folded_bytes: 0,
            settled: BTreeSet::new(),
            version: JOURNAL_VERSION,
        }
    }
}

pub(super) enum Tracked {
    Leaves(Vec<u64>),
    Agents(Vec<AgentId>),
}

#[derive(Clone)]
pub(super) struct CachedAgent {
    generation: u64,
    checkpoint: Option<Arc<str>>,
    pub(super) checkpoint_ref: Option<Arc<str>>,
    profile: Arc<str>,
    written: Written,
}

#[derive(Clone)]
enum Written {
    Changing(Arc<str>, bool),
    Settled(Arc<str>),
}

impl PartialEq for Written {
    fn eq(&self, o: &Self) -> bool {
        matches!((self, o), (Self::Changing(a, _), Self::Changing(b, _)) | (Self::Settled(a), Self::Settled(b)) if a == b)
    }
}

impl CachedAgent {
    fn stored(r: &AgentRecord, key: Arc<str>, json: Arc<str>) -> Self {
        let written = if r.changing() {
            Written::Changing(json, false)
        } else {
            Written::Settled(key)
        };
        Self {
            generation: 0,
            checkpoint: r.checkpoint_ref.clone(),
            checkpoint_ref: r.checkpoint_ref.clone(),
            profile: Arc::clone(&r.profile),
            written,
        }
    }
    pub(super) const fn at(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }
}

pub(super) struct AgentEntry {
    pub(super) generation: u64,
    pub(super) checkpoint: Option<Arc<str>>,
    pub(super) unchanged: bool,
    pub(super) agent: PersistedAgent,
}

pub(super) struct MessagesSnapshot {
    pub(super) kept: Option<usize>,
    pub(super) messages: Vec<AgentMessage>,
}

#[derive(Clone)]
pub(super) struct ColdLeaf {
    pub(super) key: Arc<str>,
    pub(super) listing: Option<Arc<[ListedAgent]>>,
    pub(super) pending: Option<Arc<LeafPending>>,
    stub: Arc<str>,
    bytes: usize,
}

pub(super) struct JournalSnapshot {
    pub(super) fold: bool,
    pub(super) cold: OrdMap<u64, ColdLeaf>,
    pub(super) agents: Vec<(u64, Vec<(AgentId, AgentEntry)>)>,
    pub(super) messages: MessagesSnapshot,
    pub(super) logged: MessageLog,
    pub(super) next_message_id: u64,
    pub(super) pending: Vec<MessageId>,
    pub(super) records: Vec<Record>,
    pub(super) acknowledged: Vec<(AgentId, Arc<str>)>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentProfile {
    descriptor: AgentDescriptor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding_task: Option<String>,
    output_schema: Arc<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_context: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentLeaf {
    agents: Vec<(u64, Box<RawValue>)>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LeafStub {
    bytes: usize,
    agents: Vec<AgentStub>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AgentStub {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) context: Option<String>,
    pub(super) id: AgentId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) parent: Option<AgentId>,
    pub(super) session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) spawned: Option<Spawned>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AgentRecord {
    profile: Arc<str>,
    status: AgentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_output: Option<Value>,
    #[serde(default, skip_serializing_if = "Not::not")]
    output_in_status: bool,
    #[serde(default)]
    next_instruction_revision: u64,
    #[serde(default)]
    turn_in_flight: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    resume_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkpoint_ref: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    in_flight_calls: Vec<InFlightCall>,
    #[serde(default, skip_serializing_if = "is_zero")]
    in_flight_omitted: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accepted_output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accepted_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_completion: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settled_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "AgentUsage::is_empty")]
    usage: AgentUsage,
    #[serde(default, skip_serializing_if = "is_zero")]
    completion_attempt: u32,
    #[serde(default, skip_serializing_if = "Not::not")]
    completion_parked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cancelled_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Not::not")]
    conversation: bool,
    #[serde(default, skip_serializing_if = "Not::not")]
    keeps_result: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    waited: Vec<Waited>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sent: Vec<Sent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spawned: Option<Spawned>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unstarted: Option<Unstarted>,
}

fn agent_record(
    a: PersistedAgent,
    stored: Option<Arc<str>>,
    unchanged: bool,
    recs: &mut Vec<Record>,
) -> IoResult<AgentRecord> {
    let profile = match stored {
        Some(p) if unchanged => p,
        stored => {
            let prof = AgentProfile {
                descriptor: a.descriptor,
                binding_task: a.binding_task,
                output_schema: a.output_schema,
                host_context: a.host_context,
            };
            let (p, json) = encoded(&prof)?;
            if stored.as_ref() != Some(&p) {
                recs.push((Arc::clone(&p), json));
            }
            p
        }
    };
    Ok(AgentRecord {
        profile,
        status: a.status,
        last_output: a.last_output,
        output_in_status: a.output_in_status,
        next_instruction_revision: a.next_instruction_revision,
        turn_in_flight: a.turn_in_flight,
        resume_attempts: a.resume_attempts,
        checkpoint_ref: a.checkpoint_ref,
        in_flight_calls: a.in_flight_calls,
        in_flight_omitted: a.in_flight_omitted,
        accepted_output: a.accepted_output,
        accepted_revision: a.accepted_revision,
        pending_completion: a.pending_completion,
        settled_revision: a.settled_revision,
        usage: a.usage,
        completion_attempt: a.completion_attempt,
        completion_parked: a.completion_parked,
        cancelled_revision: a.cancelled_revision,
        conversation: a.conversation,
        keeps_result: a.keeps_result,
        waited: a.waited,
        sent: a.sent,
        spawned: a.spawned,
        unstarted: a.unstarted,
    })
}

async fn load_spread<T: Send + 'static, O: Send + 'static>(
    store: &dyn SubagentStore,
    root: &str,
    items: Vec<(Arc<str>, T)>,
    parse: impl Fn(Arc<str>, T, String) -> IoResult<O> + Clone + Send + Sync + 'static,
) -> IoResult<Vec<O>> {
    let raw = verified(
        store,
        root,
        items.iter().map(|(k, _)| k.to_string()).collect(),
    )
    .await?;
    spread(items.into_iter().zip(raw).collect(), move |((k, t), j)| {
        parse(k, t, j)
    })
    .await
}

pub(super) async fn load_agents(
    store: &dyn SubagentStore,
    root: &str,
    agents: Vec<(AgentId, Arc<str>)>,
) -> IoResult<Vec<PersistedAgent>> {
    let raw = verified(store, root, str_keys(agents.iter().map(|(_, k)| k))).await?;
    let records = agents
        .into_iter()
        .zip(&raw)
        .map(|((id, k), j)| {
            Ok((
                id,
                Arc::clone(&k),
                from_json(j, &format!("invalid subagent journal record {k}"))?,
            ))
        })
        .collect::<IoResult<Vec<_>>>()?;
    load_with_profiles(store, root, records, agent_from).await
}

#[inline(never)]
fn read_leaves<'a>(
    store: &'a dyn SubagentStore,
    root: &'a str,
    leaves: Vec<LeafKey>,
) -> StoreFut<'a, Vec<LeafRecords>> {
    let items = leaves.into_iter().map(|(i, k)| (k, i)).collect();
    Box::pin(load_spread(store, root, items, |key, idx, json| {
        let ctx = format!("invalid subagent journal leaf {key}");
        let leaf: AgentLeaf = from_json(&json, &ctx)?;
        let mut agents = Vec::with_capacity(leaf.agents.len());
        for (id, raw) in leaf.agents {
            if id >> LEAF_AGENT_BITS != idx {
                return Err(Error::other(format!(
                    "subagent journal leaf {key} holds agent {id} of another leaf"
                )));
            }
            let rec: AgentRecord = from_json(raw.get(), &ctx)?;
            let j: Arc<str> = raw.get().into();
            agents.push((AgentId::new(id), rec, record_key(Arc::clone(&j)), j));
        }
        Ok((idx, json.len(), agents))
    }))
}

async fn ingest_leaves(
    store: &dyn SubagentStore,
    root: &str,
    leaves: Vec<LeafKey>,
    stored: &mut JournalCache,
) -> IoResult<Vec<AgentRec>> {
    let mut records = Vec::new();
    for (idx, bytes, agents) in read_leaves(store, root, leaves).await? {
        stored.leaf_bytes.insert(idx, bytes);
        stored.folded_bytes += bytes;
        for (id, rec, key, json) in agents {
            stored
                .agents
                .insert(id, CachedAgent::stored(&rec, Arc::clone(&key), json));
            records.push((id, key, rec));
        }
    }
    Ok(records)
}

pub(super) struct Leaves {
    pub(super) agents: Vec<PersistedAgent>,
    pub(super) cold: Vec<(u64, ColdLeaf, Vec<AgentStub>)>,
}

#[inline(never)]
pub(super) fn load_leaves<'a>(
    store: &'a dyn SubagentStore,
    root: &'a str,
    leaves: Option<AgentPages>,
    changed: Vec<(AgentId, Arc<str>, Changed)>,
    stored: &'a mut JournalCache,
) -> StoreFut<'a, Leaves> {
    Box::pin(async move {
        let leaves = match leaves {
            Some(l) => {
                let (l, tree) = l.tree(store, root).await?;
                stored.tree = tree;
                l
            }
            None => Vec::new(),
        };
        let touched: BTreeSet<_> = changed.iter().map(|(id, _, _)| leaf_of(*id)).collect();
        let (mut settled, mut live) = (Vec::new(), Vec::new());
        for (leaf, key) in leaves {
            match stored.tree.stub(leaf) {
                Some(stub) if !touched.contains(&leaf) => {
                    settled.push((
                        Arc::clone(stub),
                        (leaf, key, stored.tree.pending(leaf).cloned()),
                    ));
                }
                _ => live.push((leaf, key)),
            }
        }
        let stubs = load_spread(store, root, settled, |stub, (leaf, key, pending), json| {
            let read: LeafStub =
                from_json(&json, &format!("invalid subagent journal stub {stub}"))?;
            if !read.agents.iter().map(|a| a.id).eq(leaf_ids(leaf)) {
                return Err(Error::other(format!(
                    "subagent journal stub {stub} does not list the agents of its leaf"
                )));
            }
            let c = ColdLeaf {
                key,
                listing: None,
                pending,
                stub,
                bytes: read.bytes,
            };
            Ok((leaf, (c, read.agents)))
        })
        .await?;
        let mut cold: BTreeMap<_, _> = stubs.into_iter().collect();
        let ctxs: BTreeSet<_> = cold
            .values()
            .flat_map(|(_, a)| a)
            .filter_map(|a| a.context.clone())
            .collect();
        if !ctxs.is_empty() {
            let cancelled = store
                .cancelled_turns(root, ctxs.into_iter().collect())
                .await?;
            let wake: Vec<_> = cold
                .iter()
                .filter(|(_, (_, a))| {
                    a.iter()
                        .any(|x| x.context.as_ref().is_some_and(|c| cancelled.contains(c)))
                })
                .map(|(&l, _)| l)
                .collect();
            live.extend(
                wake.into_iter()
                    .filter_map(|l| cold.remove(&l).map(|(c, _)| (l, c.key))),
            );
        }
        let mut records = ingest_leaves(store, root, live, stored).await?;
        if !changed.is_empty() {
            let mut latest: BTreeMap<_, _> =
                records.into_iter().map(|(id, k, r)| (id, (k, r))).collect();
            let mut unfolded = BTreeSet::new();
            for (id, key, ch) in changed {
                let rec = ch.onto(latest.get(&id).map(|(_, r)| r))?;
                latest.insert(id, (key, rec));
                unfolded.insert(id);
            }
            for id in unfolded {
                let (_, rec) = &latest[&id];
                let (k, j) = encoded(rec)?;
                stored.agents.insert(id, CachedAgent::stored(rec, k, j));
            }
            records = latest.into_iter().map(|(id, (k, r))| (id, k, r)).collect();
        }
        let mut agents = load_with_profiles(store, root, records, agent_from).await?;
        let mut parents: Vec<_> = agents.iter().filter_map(|a| a.descriptor.parent).collect();
        loop {
            let above: Vec<_> = parents
                .drain(..)
                .map(leaf_of)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .filter_map(|l| cold.remove(&l).map(|(c, _)| (l, c.key)))
                .collect();
            if above.is_empty() {
                break;
            }
            let recs = ingest_leaves(store, root, above, stored).await?;
            let loaded = load_with_profiles(store, root, recs, agent_from).await?;
            parents.extend(loaded.iter().filter_map(|a| a.descriptor.parent));
            agents.extend(loaded);
        }
        for (&leaf, (c, _)) in &cold {
            stored.leaf_bytes.insert(leaf, c.bytes);
            stored.folded_bytes += c.bytes;
        }
        Ok(Leaves {
            agents,
            cold: cold.into_iter().map(|(l, (c, a))| (l, c, a)).collect(),
        })
    })
}

#[inline(never)]
pub(super) fn load_cold<'a>(
    store: &'a dyn SubagentStore,
    root: &'a str,
    leaves: Vec<LeafKey>,
) -> StoreFut<'a, Vec<(PersistedAgent, CachedAgent)>> {
    Box::pin(async move {
        let (mut records, mut cached) = (Vec::new(), Vec::new());
        for (_, _, agents) in read_leaves(store, root, leaves).await? {
            for (id, rec, key, json) in agents {
                cached.push(CachedAgent::stored(&rec, Arc::clone(&key), json));
                records.push((id, key, rec));
            }
        }
        Ok(load_with_profiles(store, root, records, agent_from)
            .await?
            .into_iter()
            .zip(cached)
            .collect())
    })
}

pub(super) async fn list_cold(
    store: &dyn SubagentStore,
    root: &str,
    leaves: Vec<LeafKey>,
) -> IoResult<Vec<(u64, Arc<str>, Arc<[ListedAgent]>)>> {
    let keys: HashMap<_, _> = leaves.iter().cloned().collect();
    let mut records = Vec::new();
    for (_, _, agents) in read_leaves(store, root, leaves).await? {
        for (id, rec, key, _) in agents {
            if !rec.settled() && !rec.queued() && !rec.announcing() {
                return Err(Error::other(format!(
                    "cold subagent journal record {key} of agent {id} is not settled"
                )));
            }
            records.push((id, key, rec));
        }
    }
    let mut by_leaf = BTreeMap::<u64, Vec<ListedAgent>>::new();
    for a in load_with_profiles(store, root, records, listed_from).await? {
        by_leaf.entry(leaf_of(a.id)).or_default().push(a);
    }
    by_leaf
        .into_iter()
        .map(|(leaf, agents)| {
            let key = keys.get(&leaf).cloned().ok_or_else(|| {
                Error::other(format!("subagent journal leaf {leaf} was not requested"))
            })?;
            Ok((leaf, key, agents.into()))
        })
        .collect()
}

async fn load_with_profiles<T: Send + 'static>(
    store: &dyn SubagentStore,
    root: &str,
    records: Vec<AgentRec>,
    build: fn(AgentId, AgentRecord, AgentProfile) -> T,
) -> IoResult<Vec<T>> {
    let items = records
        .into_iter()
        .map(|(id, k, r)| (Arc::clone(&r.profile), (id, k, r)))
        .collect();
    load_spread(store, root, items, move |_, (id, key, rec), prof| {
        let profile: AgentProfile =
            from_json(&prof, &format!("invalid subagent journal record {key}"))?;
        if profile.descriptor.id != id {
            return Err(Error::other(format!(
                "subagent journal record {key} does not describe agent {id}"
            )));
        }
        Ok(build(id, rec, profile))
    })
    .await
}

#[inline(never)]
fn verified<'a>(
    store: &'a dyn SubagentStore,
    root: &'a str,
    keys: Vec<String>,
) -> StoreFut<'a, Vec<String>> {
    Box::pin(async move {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let records = store.load_records(root, keys.clone()).await?;
        if records.len() != keys.len() {
            return Err(Error::other(format!(
                "subagent journal store answered {} of {} records",
                records.len(),
                keys.len()
            )));
        }
        if !store.verifies_records() {
            for (k, j) in keys.iter().zip(&records) {
                if !key_matches(j, k) {
                    return Err(Error::other(format!(
                        "subagent journal record {k} does not match its content"
                    )));
                }
            }
        }
        Ok(records)
    })
}

fn listed_from(id: AgentId, r: AgentRecord, p: AgentProfile) -> ListedAgent {
    let completed = matches!(r.status, AgentStatus::Completed { .. });
    ListedAgent {
        budget_usd: p.descriptor.budget_usd,
        completion_revision: completed.then_some(r.settled_revision).flatten(),
        id,
        last_output: if completed { None } else { r.last_output },
        model: p.descriptor.model,
        parent: p.descriptor.parent,
        reasoning_mode: p.descriptor.reasoning_mode,
        recoverable: r.checkpoint_ref.is_some(),
        role: bounded_summary(&p.descriptor.role),
        status: r.status,
        task: bounded_summary(&p.descriptor.task),
        thinking: p.descriptor.thinking,
        usage: r.usage,
    }
}

fn agent_from(_id: AgentId, r: AgentRecord, p: AgentProfile) -> PersistedAgent {
    let mut agent = PersistedAgent {
        descriptor: p.descriptor,
        binding_task: p.binding_task,
        status: r.status,
        output_schema: p.output_schema,
        host_context: p.host_context,
        last_output: r.last_output,
        output_in_status: r.output_in_status,
        next_instruction_revision: r.next_instruction_revision,
        turn_in_flight: r.turn_in_flight,
        resume_attempts: r.resume_attempts,
        checkpoint: None,
        native_checkpoint: None,
        checkpoint_ref: r.checkpoint_ref,
        in_flight_calls: r.in_flight_calls,
        in_flight_omitted: r.in_flight_omitted,
        accepted_output: r.accepted_output,
        accepted_revision: r.accepted_revision,
        pending_completion: r.pending_completion,
        settled_revision: r.settled_revision,
        usage: r.usage,
        completion_attempt: r.completion_attempt,
        completion_parked: r.completion_parked,
        cancelled_revision: r.cancelled_revision,
        conversation: r.conversation,
        keeps_result: r.keeps_result,
        waited: r.waited,
        sent: r.sent,
        spawned: r.spawned,
        unstarted: r.unstarted,
    };
    agent.expand();
    agent
}

pub(super) struct EncodedJournal {
    pub(super) payload: String,
    pub(super) records: Vec<Record>,
    pub(super) acknowledged: Vec<(AgentId, Arc<str>)>,
    update: JournalCache,
}

impl JournalCache {
    pub(super) fn take_settled(&mut self) -> BTreeSet<u64> {
        std::mem::take(&mut self.settled)
    }
    pub(super) fn settles(&self) -> bool {
        !self.settled.is_empty()
    }
    pub(super) fn written(&self, id: AgentId, g: u64, cp: Option<&Arc<str>>) -> bool {
        self.agent(id, g, cp).is_some() && !self.unfolded.contains(&id) && !self.dirty.contains(&id)
    }
    pub(super) fn cold(&self, leaf: u64) -> Option<ColdLeaf> {
        Some(ColdLeaf {
            key: Arc::clone(self.tree.get(0, leaf)?),
            listing: None,
            pending: self.tree.pending(leaf).cloned(),
            stub: Arc::clone(self.tree.stub(leaf)?),
            bytes: *self.leaf_bytes.get(&leaf)?,
        })
    }
    pub(super) fn cool(&mut self, leaf: u64) {
        for id in leaf_ids(leaf) {
            self.agents.remove(&id);
        }
    }
    pub(super) fn warm(&mut self, agents: Vec<(AgentId, CachedAgent)>) {
        for (id, c) in agents {
            if !self.agents.contains_key(&id) {
                self.agents.insert(id, c);
            }
        }
    }
    pub(super) fn stored(mut self, folds_all: bool) -> Option<Self> {
        (!folds_all && !self.folds_all).then(|| {
            self.full = false;
            self
        })
    }
    pub(super) fn restored(&mut self, id: AgentId, g: u64) {
        if let Some(a) = self.agents.get_mut(&id) {
            a.generation = g;
        }
    }
    pub(super) fn adopt(&mut self, stored: Self) {
        if self.full && stored.deltas() && self.version >= stored.version {
            let v = self.version;
            *self = stored;
            self.version = v;
        }
    }
    pub(super) fn agent(&self, id: AgentId, g: u64, cp: Option<&Arc<str>>) -> Option<&CachedAgent> {
        self.agents
            .get(&id)
            .filter(|c| c.generation == g && c.checkpoint.as_ref() == cp)
    }
    pub(super) const fn logged_ids(&self) -> &Vector<MessageId> {
        &self.logged_ids
    }
    pub(super) const fn sealed_messages(&self) -> usize {
        self.logged_ids.len() - self.message_tail.len() - self.unfolded_messages.len()
    }
    pub(super) const fn written_as(mut self, version: u32) -> Self {
        self.version = version;
        self
    }
    pub(super) const fn deltas(&self) -> bool {
        self.version > TREE_JOURNAL_VERSION
    }
    const fn changes_fields(&self) -> bool {
        self.version > DELTA_JOURNAL_VERSION
    }
    pub(super) const fn stubs(&self) -> bool {
        self.version > FIELDS_JOURNAL_VERSION
    }
    const fn stubs_pending(&self) -> bool {
        self.version > STUB_JOURNAL_VERSION
    }
    pub(super) const fn folds(&self, rewritten: bool, quiescent: bool) -> bool {
        self.full
            || rewritten
            || !self.deltas()
            || self.delta_bytes >= self.folded_bytes
            || (quiescent && self.stubs() && !self.deltas.is_empty())
    }
    pub(super) const fn logged(&self) -> Option<MessageLog> {
        self.logged
    }
    pub(super) fn track(&mut self, ids: impl IntoIterator<Item = AgentId>) {
        if !self.full {
            self.dirty.extend(ids);
        }
    }
    pub(super) fn tracked(&self, fold: bool, all: impl FnOnce() -> Vec<AgentId>) -> Tracked {
        if !fold {
            return Tracked::Agents(self.dirty.iter().copied().collect());
        }
        let mut leaves: Vec<_> = if self.full {
            all().into_iter().map(leaf_of).collect()
        } else {
            self.dirty
                .iter()
                .chain(&self.unfolded)
                .map(|&id| leaf_of(id))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        };
        leaves.dedup();
        Tracked::Leaves(leaves)
    }
    fn push_delta(&mut self, mut entry: Arc<str>, records: &mut Vec<Record>) -> IoResult<()> {
        for level in 0.. {
            if self.deltas.len() == level {
                self.deltas.push(Vector::new());
            }
            self.deltas[level].push_back(entry);
            if self.deltas[level].len() < DELTA_PAGE {
                return Ok(());
            }
            let deltas = std::mem::take(&mut self.deltas[level])
                .into_iter()
                .collect();
            let (key, json) = encoded(&DeltaPage { deltas })?;
            records.push((Arc::clone(&key), json));
            entry = key;
        }
        unreachable!()
    }
    fn write_message_leaf(&mut self, sealed: usize, records: &mut Vec<Record>) -> IoResult<()> {
        let leaf = u64::try_from(sealed / PAGE_MESSAGES).map_err(Error::other)?;
        let (key, json) = message_leaf(&self.message_tail);
        if self.messages.get(0, leaf) != Some(&key) {
            records.push((Arc::clone(&key), json));
            self.messages.set(0, leaf, key);
        }
        Ok(())
    }
    pub(super) fn committed(&mut self, encoded: EncodedJournal) {
        *self = encoded.update;
    }
}

impl JournalSnapshot {
    pub(super) fn encode(self, cache: &JournalCache) -> IoResult<EncodedJournal> {
        let (mut records, mut u) = (self.records, cache.clone());
        if u.full {
            (u.agents, u.tree, u.leaf_bytes, u.folded_bytes) = Default::default();
            for (&leaf, cold) in &self.cold {
                u.tree.set(0, leaf, Arc::clone(&cold.key));
                if u.stubs() {
                    let pend = cold.pending.clone().filter(|_| u.stubs_pending());
                    u.tree.set_stub(leaf, Some(Arc::clone(&cold.stub)), pend);
                }
                u.leaf_bytes.insert(leaf, cold.bytes);
                u.folded_bytes += cold.bytes;
            }
        }
        u.full = false;
        u.dirty.clear();
        let (mut changed, mut fields) = (Vec::new(), Vec::new());
        let (stubbed, stubs_pending) = (self.fold && u.stubs(), u.stubs_pending());
        for (leaf, agents) in self.agents {
            let mut entries = Vec::with_capacity(agents.len());
            let mut stubs = Vec::with_capacity(if stubbed { agents.len() } else { 0 });
            let mut settled = stubbed && agents.len() == leaf_ids(leaf).count();
            let mut pending = LeafPending::default();
            for (id, entry) in agents {
                let stored = u.agents.get(&id).map(|c| Arc::clone(&c.profile));
                let root_child = entry.agent.descriptor.parent.is_none();
                let ctx = entry
                    .agent
                    .host_context
                    .clone()
                    .filter(|_| settled && stubs_pending && root_child);
                if settled {
                    stubs.push(AgentStub {
                        context: None,
                        id,
                        parent: entry.agent.descriptor.parent,
                        session: entry.agent.descriptor.session_id.clone(),
                        spawned: entry.agent.spawned.clone(),
                    });
                }
                let rec = agent_record(entry.agent, stored, entry.unchanged, &mut records)?;
                if settled && !rec.settled() {
                    if stubs_pending && rec.queued() {
                        pending.unstarted.push(id);
                        if let Some(st) = stubs.last_mut() {
                            st.context = ctx;
                        }
                    } else if let Some(rev) = rec.pending_completion
                        && stubs_pending
                        && root_child
                        && rec.announcing()
                    {
                        pending.completions.push((id, rev));
                    } else {
                        settled = false;
                    }
                }
                let json = to_json(&rec)?;
                let written = if rec.changing() {
                    Written::Changing(Arc::clone(&json), true)
                } else {
                    Written::Settled(record_key(Arc::clone(&json)))
                };
                let same = u.agents.get(&id).is_some_and(|s| s.written == written);
                let cached = CachedAgent {
                    generation: entry.generation,
                    checkpoint: entry.checkpoint,
                    checkpoint_ref: rec.checkpoint_ref,
                    profile: rec.profile,
                    written,
                };
                let prev = u.agents.insert(id, cached);
                if self.fold {
                    entries.push((id.get(), json));
                    continue;
                }
                if same {
                    let l = leaf_of(id);
                    if u.tree.stub(l).is_some() && u.tree.pending(l).is_none() {
                        u.settled.insert(l);
                    }
                    continue;
                }
                u.unfolded.insert(id);
                let patch = match prev {
                    Some(CachedAgent {
                        written: Written::Changing(j, true),
                        ..
                    }) if u.changes_fields() => changed_fields(&j, &json),
                    _ => None,
                };
                match patch {
                    Some(p) => fields.push((id.get(), p)),
                    None => changed.push((id.get(), json)),
                }
            }
            if !self.fold || entries.is_empty() {
                continue;
            }
            let (key, json) = agent_leaf(&entries);
            let stub = if settled {
                let (stub, rec) = encoded(&LeafStub {
                    bytes: json.len(),
                    agents: stubs,
                })?;
                if u.tree.stub(leaf) != Some(&stub) {
                    records.push((Arc::clone(&stub), rec));
                }
                if pending.is_empty() {
                    u.settled.insert(leaf);
                }
                Some(stub)
            } else {
                None
            };
            let pend = (stub.is_some() && !pending.is_empty()).then(|| Arc::new(pending));
            u.tree.set_stub(leaf, stub, pend);
            if u.tree.get(0, leaf) != Some(&key) {
                let old = u.leaf_bytes.insert(leaf, json.len()).unwrap_or(0);
                u.folded_bytes = u.folded_bytes + json.len() - old;
                records.push((Arc::clone(&key), json));
                u.tree.set(0, leaf, key);
            }
        }
        let agent_leaves = u.tree.encode(&mut records)?;
        let MessagesSnapshot { kept, messages } = self.messages;
        let mut appended = Vec::new();
        if self.fold {
            let mut sealed = u.sealed_messages();
            let mut unfolded = std::mem::take(&mut u.unfolded_messages);
            if let Some(kept) = kept {
                (sealed, unfolded, u.message_tail) =
                    (kept * PAGE_MESSAGES, Vector::new(), Vector::new());
                u.logged_ids = u.logged_ids.take(sealed);
                u.messages
                    .truncate(u64::try_from(kept).map_err(Error::other)?);
            }
            let written = !unfolded.is_empty() || !messages.is_empty();
            for m in messages {
                u.logged_ids.push_back(m.id);
                unfolded.push_back(to_json(&m)?);
            }
            for json in unfolded {
                u.message_tail.push_back(json);
                if u.message_tail.len() == PAGE_MESSAGES {
                    u.write_message_leaf(sealed, &mut records)?;
                    u.message_tail = Vector::new();
                    sealed += PAGE_MESSAGES;
                }
            }
            if written && !u.message_tail.is_empty() {
                u.write_message_leaf(sealed, &mut records)?;
            }
            (u.unfolded, u.deltas, u.delta_bytes) = Default::default();
        } else {
            if kept.is_some() {
                return Err(Error::other(
                    "a subagent journal delta cannot rewrite the message log",
                ));
            }
            for m in messages {
                let json = to_json(&m)?;
                u.logged_ids.push_back(m.id);
                u.unfolded_messages.push_back(Arc::clone(&json));
                appended.push(json);
            }
        }
        let message_leaves = u.messages.encode(&mut records)?;
        if !changed.is_empty() || !fields.is_empty() || !appended.is_empty() {
            let (key, json) = journal_delta(&changed, &fields, &appended);
            u.delta_bytes += json.len();
            records.push((Arc::clone(&key), json));
            u.push_delta(key, &mut records)?;
        }
        u.logged = Some(self.logged);
        let deltas = u
            .deltas
            .iter()
            .map(|l| l.iter().cloned().collect())
            .collect();
        let messages = PersistedMessages {
            next_message_id: self.next_message_id,
            leaves: message_leaves,
            pending: self.pending,
            ..Default::default()
        };
        let scope = PersistedScope {
            version: u.version,
            agent_leaves,
            messages,
            deltas,
            ..Default::default()
        };
        let payload = serde_json::to_string(&scope).map_err(Error::other)?;
        Ok(EncodedJournal {
            payload,
            records,
            acknowledged: self.acknowledged,
            update: u,
        })
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct PersistedAgent {
    pub(super) descriptor: AgentDescriptor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) binding_task: Option<String>,
    pub(super) status: AgentStatus,
    pub(super) output_schema: Arc<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) host_context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) last_output: Option<Value>,
    #[serde(default, skip_serializing_if = "Not::not")]
    pub(super) output_in_status: bool,
    #[serde(default)]
    pub(super) next_instruction_revision: u64,
    #[serde(default)]
    pub(super) turn_in_flight: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(super) resume_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) checkpoint: Option<JournaledCheckpoint>,
    #[serde(default, skip_serializing)]
    pub(super) native_checkpoint: Option<PersistedNative>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) checkpoint_ref: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) in_flight_calls: Vec<InFlightCall>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(super) in_flight_omitted: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) accepted_output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) accepted_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pending_completion: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) settled_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "AgentUsage::is_empty")]
    pub(super) usage: AgentUsage,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(super) completion_attempt: u32,
    #[serde(default, skip_serializing_if = "Not::not")]
    pub(super) completion_parked: bool,
    #[serde(default, skip_serializing_if = "Not::not")]
    pub(super) conversation: bool,
    #[serde(default, skip_serializing_if = "Not::not")]
    pub(super) keeps_result: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cancelled_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) waited: Vec<Waited>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) sent: Vec<Sent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) spawned: Option<Spawned>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) unstarted: Option<Unstarted>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Waited {
    pub(super) session: String,
    pub(super) call: String,
    pub(super) mark: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Sent {
    pub(super) session: String,
    pub(super) call: String,
    pub(super) message: MessageId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) disposition: Option<MessageDisposition>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Unstarted {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    harness: Option<HarnessFamily>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thinking: Option<Thinking>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_mode: Option<ReasoningMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(default, skip_serializing_if = "Not::not")]
    stateless_http: bool,
    #[serde(skip)]
    pub(super) restored: bool,
    #[serde(skip)]
    pub(super) reopened: bool,
    #[serde(skip)]
    pub(super) assign: bool,
}

impl Unstarted {
    pub(super) fn of(o: &SpawnOptions) -> Self {
        Self {
            harness: o.selected_harness(),
            model: o.selected_harness_model(),
            thinking: o.selected_thinking(),
            reasoning_mode: o.selected_reasoning_mode(),
            provider: o.selected_provider().map(str::to_owned),
            stateless_http: o.stateless_http,
            restored: false,
            reopened: false,
            assign: false,
        }
    }
    pub(super) fn reissued(&self) -> Self {
        Self {
            restored: false,
            ..self.clone()
        }
    }
    pub(super) fn options(&self, id: &str) -> SpawnOptions {
        let mut o = SpawnOptions::new().session_id(id);
        if let Some(h) = self.harness.clone() {
            o = o.harness(h);
        }
        if let Some(m) = self.model.clone() {
            o = o.harness_model(m);
        }
        if let Some(t) = self.thinking {
            o = o.thinking(t);
        }
        if let Some(r) = self.reasoning_mode {
            o = o.reasoning_mode(r);
        }
        if let Some(p) = &self.provider {
            o = o.provider(p);
        }
        o.stateless_http = self.stateless_http;
        o
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Spawned {
    pub(super) session: String,
    pub(super) call: String,
}

pub(super) fn cell_of(call: &str) -> &str {
    call.rsplit_once("/code-").map_or(call, |(cell, _)| cell)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "JournaledCall", into = "JournaledCall")]
pub(super) struct InFlightCall {
    pub(super) call_id: String,
    pub(super) tool: String,
    pub(super) arguments: String,
    pub(super) state: CallState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CallState {
    Restored {
        result_recorded: bool,
        yielded: bool,
    },
    Live {
        parent_call_id: Option<String>,
        progress: CallProgress,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CallProgress {
    Started,
    Recorded,
    Yielded,
    Settled,
    Committable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct JournaledCall {
    call_id: String,
    tool: String,
    arguments: String,
    #[serde(default, skip_serializing_if = "Not::not")]
    result_recorded: bool,
    #[serde(default, skip_serializing_if = "Not::not")]
    yielded: bool,
}

impl From<JournaledCall> for InFlightCall {
    fn from(c: JournaledCall) -> Self {
        let state = CallState::Restored {
            result_recorded: c.result_recorded,
            yielded: c.yielded,
        };
        Self {
            call_id: c.call_id,
            tool: c.tool,
            arguments: c.arguments,
            state,
        }
    }
}

impl From<InFlightCall> for JournaledCall {
    fn from(c: InFlightCall) -> Self {
        let (result_recorded, yielded) = (c.result_recorded(), c.yielded());
        Self {
            call_id: c.call_id,
            tool: c.tool,
            arguments: c.arguments,
            result_recorded,
            yielded,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct OmittedProgress {
    pub(super) settled: u32,
    pub(super) committable: u32,
    pub(super) nested: HashMap<String, u32>,
}

impl InFlightCall {
    pub(super) fn new(
        call_id: &str,
        tool: &str,
        args: Option<&Value>,
        parent: Option<&str>,
    ) -> Self {
        let arguments = match args {
            Some(Value::String(t)) => t.clone(),
            Some(v) => v.to_string(),
            None => String::new(),
        };
        let state = CallState::Live {
            parent_call_id: parent.map(str::to_owned),
            progress: CallProgress::Started,
        };
        Self {
            call_id: call_id.to_owned(),
            tool: tool.to_owned(),
            arguments,
            state,
        }
    }
    pub(super) const fn result_recorded(&self) -> bool {
        match &self.state {
            CallState::Restored {
                result_recorded, ..
            } => *result_recorded,
            CallState::Live { progress, .. } => !matches!(progress, CallProgress::Started),
        }
    }
    pub(super) const fn yielded(&self) -> bool {
        match &self.state {
            CallState::Restored { yielded, .. } => *yielded,
            CallState::Live { progress, .. } => matches!(progress, CallProgress::Yielded),
        }
    }
    pub(super) fn live(&self, progress: CallProgress) -> bool {
        matches!(&self.state, CallState::Live { progress: p, .. } if *p == progress)
    }
}

pub(super) fn retain_call(calls: &mut Vec<InFlightCall>, call: InFlightCall) {
    calls.retain(|c| c.call_id != call.call_id);
    calls.push(call);
}

pub(super) fn in_flight_evidence(calls: &[InFlightCall], omitted: u32) -> Option<String> {
    if calls.is_empty() && omitted == 0 {
        return None;
    }
    let mut lines: Vec<_> = calls
        .iter()
        .map(|c| {
            let st = if c.yielded() {
                "yielded; still running at the restart"
            } else if c.result_recorded() {
                "a result was observed before the restart"
            } else {
                "started; no result was observed before the restart"
            };
            format!(
                "- {} (call_id {}; {st}): {}",
                c.tool, c.call_id, c.arguments
            )
        })
        .collect();
    if omitted > 0 {
        lines.push(format!(
            "- {omitted} additional observed call(s) omitted; this is not a complete history."
        ));
    }
    Some(format!(
        "Tool calls observed during the interrupted turn whose results are not known to be in \
         your restored history (calls already committed to it are not listed). A listed call \
         whose result your history shows now continued across the restart, and that result is \
         its real one; any whose result is absent from it may or may not have taken effect. \
         This summary is \
         not a receipt: consult your retained history and reconcile tool receipts or external \
         effects before repeating any of them:\n{}",
        lines.join("\n")
    ))
}

pub(super) fn resume_message(calls: &[InFlightCall], omitted: u32) -> String {
    let quoted: Vec<_> = calls
        .iter()
        .map(|c| InFlightCall {
            arguments: clip(&c.arguments, RESUME_ARGUMENT_BYTES),
            ..c.clone()
        })
        .collect();
    for dropped in 0..=quoted.len() {
        let om = omitted.saturating_add(u32::try_from(dropped).unwrap_or(u32::MAX));
        let msg = match in_flight_evidence(&quoted[dropped..], om) {
            Some(ev) => format!("{RESUME_MESSAGE}\n\n{ev}"),
            None => RESUME_MESSAGE.to_owned(),
        };
        if dropped == quoted.len() || msg.len() <= RESUME_MESSAGE_BYTES {
            return msg;
        }
    }
    unreachable!()
}

fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}… ({} more bytes not shown)",
        &text[..end],
        text.len() - end
    )
}

pub(super) enum JournaledCheckpoint {
    Current(SessionCheckpoint),
    LegacyCodex(Value),
}

impl Serialize for JournaledCheckpoint {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Current(cp) => cp.serialize(s),
            Self::LegacyCodex(v) => v.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for JournaledCheckpoint {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        if v.get("format").is_some() {
            serde_json::from_value(v)
                .map(Self::Current)
                .map_err(serde::de::Error::custom)
        } else {
            Ok(Self::LegacyCodex(v))
        }
    }
}

impl JournaledCheckpoint {
    fn checkpoint(&self, lineage: &Lineage) -> IoResult<SessionCheckpoint> {
        match self {
            Self::Current(cp) => {
                cp.validate().map_err(Error::other)?;
                Ok(cp.clone())
            }
            Self::LegacyCodex(v) => Ok(legacy_codex_checkpoint(v, lineage)?),
        }
    }
}

#[derive(Debug)]
pub(super) enum LegacyCheckpointError {
    Codex(String),
    Native(String),
}

impl fmt::Display for LegacyCheckpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (kind, d) = match self {
            Self::Codex(d) => ("Codex", d),
            Self::Native(d) => ("native", d),
        };
        write!(f, "invalid journaled {kind} checkpoint: {d}")
    }
}
impl std::error::Error for LegacyCheckpointError {}
impl From<LegacyCheckpointError> for Error {
    fn from(e: LegacyCheckpointError) -> Self {
        Self::new(ErrorKind::InvalidData, e)
    }
}

fn legacy_field<T: DeserializeOwned>(
    m: &mut serde_json::Map<String, Value>,
    name: &str,
) -> Result<T, LegacyCheckpointError> {
    let v = m
        .remove(name)
        .ok_or_else(|| LegacyCheckpointError::Codex(format!("missing {name}")))?;
    serde_json::from_value(v)
        .map_err(|e| LegacyCheckpointError::Codex(format!("invalid {name}: {e}")))
}

fn legacy_codex_checkpoint(
    v: &Value,
    lineage: &Lineage,
) -> Result<SessionCheckpoint, LegacyCheckpointError> {
    let Value::Object(fields) = v else {
        return Err(LegacyCheckpointError::Codex("expected an object".into()));
    };
    let mut payload = fields.clone();
    let id: String = legacy_field(&mut payload, "session_id")?;
    let model: Model = legacy_field(&mut payload, "model")?;
    let thinking: Thinking = legacy_field(&mut payload, "thinking")?;
    let conv = payload.get("conversation").filter(|c| !c.is_null());
    let has_conv = conv.is_some();
    let conv_id = match conv {
        Some(c) => c
            .get("lineage_id")
            .and_then(Value::as_str)
            .ok_or_else(|| LegacyCheckpointError::Codex("conversation has no lineage".into()))?
            .to_owned(),
        None => id.clone(),
    };
    Ok(SessionCheckpoint::native(
        id,
        ModelSelection::Codex(model),
        thinking,
        lineage.clone(),
        conv_id,
        None,
        has_conv,
        Value::Object(payload),
    ))
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct PersistedNative {
    model: String,
    session_id: String,
    thinking: Thinking,
    payload: String,
    has_conversation: bool,
}

impl PersistedNative {
    fn into_checkpoint(
        self,
        lineage: &Lineage,
    ) -> Result<SessionCheckpoint, LegacyCheckpointError> {
        let model = self
            .model
            .parse()
            .map_err(|e| LegacyCheckpointError::Native(format!("invalid journaled model: {e}")))?;
        if self.session_id.trim().is_empty() {
            return Err(LegacyCheckpointError::Native("empty session ID".into()));
        }
        let payload: Value = serde_json::from_str(&self.payload)
            .map_err(|e| LegacyCheckpointError::Native(format!("payload is not JSON: {e}")))?;
        Ok(SessionCheckpoint::native(
            self.session_id.clone(),
            model,
            self.thinking,
            lineage.clone(),
            self.session_id,
            None,
            self.has_conversation,
            payload,
        ))
    }
}

pub(super) struct JournalStore(pub(super) Arc<dyn ChildJournalStore>);

impl SubagentStore for JournalStore {
    fn flush<'a>(&'a self, _root: &'a str) -> StoreFut<'a, ()> {
        self.0.flush()
    }
    fn pending_turn<'a>(&'a self, id: &'a str) -> StoreFut<'a, Option<(String, Value)>> {
        self.0.pending_turn(id.to_owned())
    }
    fn cancelled_turns<'a>(&'a self, id: &'a str, ops: Vec<String>) -> StoreFut<'a, Vec<String>> {
        self.0.cancelled_turns(id.to_owned(), ops)
    }
    fn load<'a>(&'a self, _root: &'a str) -> StoreFut<'a, Option<String>> {
        self.0.load()
    }
    fn save<'a>(
        &'a self,
        _root: &'a str,
        payload: String,
        records: Vec<Record>,
    ) -> StoreFut<'a, ()> {
        self.0.save(payload, records)
    }
    fn save_deferred<'a>(&'a self, _root: &'a str) -> StoreFut<'a, Option<DeferredJournal>> {
        self.0.save_deferred()
    }
    fn load_record<'a>(&'a self, _root: &'a str, key: &'a str) -> StoreFut<'a, String> {
        self.0.load_record(key.to_owned())
    }
    fn load_records<'a>(&'a self, _root: &'a str, keys: Vec<String>) -> StoreFut<'a, Vec<String>> {
        self.0.load_records(keys)
    }
    fn record_session<'a>(&'a self, _root: &'a str, cp: SessionCheckpoint) -> StoreFut<'a, ()> {
        self.0.record_child(cp)
    }
    fn records_sessions(&self) -> bool {
        self.0.records_children()
    }
    fn verifies_records(&self) -> bool {
        self.0.verifies_records()
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct RestoreReport {
    pub restored: usize,
    pub interrupted: Vec<AgentId>,
    pub unrecoverable: Vec<AgentId>,
    pub completed: Vec<AgentId>,
    pub unstarted: Vec<AgentId>,
}

pub(super) fn checkpoint_ref(
    s: &ChildSession,
    cp: Option<&JournalCheckpoint>,
    recs: &mut Vec<Record>,
) -> IoResult<Option<Arc<str>>> {
    Ok(match (cp, s.stored_runtime.checkpoint()) {
        (Some(cp), _) => {
            if let Some(j) = cp.unsaved() {
                recs.push((Arc::clone(&cp.key), Arc::clone(j)));
            }
            Some(Arc::clone(&cp.key))
        }
        (None, Some(snap)) => {
            let (k, j) = encoded(snap)?;
            recs.push((Arc::clone(&k), j));
            Some(k)
        }
        (None, None) => None,
    })
}

pub(super) fn persist_agent(
    s: &ChildSession,
    checkpoint_ref: Option<Arc<str>>,
    keeps_result: bool,
) -> PersistedAgent {
    let output_in_status = matches!(&s.status, AgentStatus::Completed { output } if s.last_output.as_ref() == Some(output));
    PersistedAgent {
        descriptor: s.descriptor.clone(),
        binding_task: (s.binding_task != s.descriptor.task).then(|| s.binding_task.clone()),
        status: s.status.clone(),
        output_schema: s.output_schema.clone(),
        host_context: s.host_context.as_deref().map(str::to_owned),
        last_output: (!output_in_status).then(|| s.last_output.clone()).flatten(),
        output_in_status,
        next_instruction_revision: s.next_instruction_revision,
        turn_in_flight: s.active() || matches!(s.status, AgentStatus::Running),
        resume_attempts: s.resume_attempts,
        checkpoint: None,
        native_checkpoint: None,
        checkpoint_ref,
        in_flight_calls: s.in_flight_calls.clone(),
        in_flight_omitted: s.in_flight_omitted,
        accepted_output: s.submitted_output().cloned(),
        accepted_revision: s.submitted_output().and_then(|_| s.turn_revision()),
        pending_completion: s.completion.revision(),
        settled_revision: s.settled_revision,
        usage: s.usage.clone(),
        completion_attempt: s.completion.attempt(),
        completion_parked: s.completion.parked(),
        cancelled_revision: s.cancelled_revision,
        conversation: s.conversation,
        keeps_result: keeps_result && s.follow_up_output.is_some(),
        waited: s.waited.clone(),
        sent: s.sent.clone(),
        spawned: s.spawned.clone(),
        unstarted: match &s.stored_runtime {
            StoredRuntime::Unstarted(u) => Some(Unstarted::clone(u)),
            _ => None,
        },
    }
}

impl AgentRecord {
    const fn changing(&self) -> bool {
        self.turn_in_flight || self.pending_completion.is_some()
    }
    const fn quiet(&self) -> bool {
        !self.turn_in_flight
            && self.accepted_output.is_none()
            && self.in_flight_calls.is_empty()
            && self.in_flight_omitted == 0
            && self.cancelled_revision.is_none()
            && !self.completion_parked
    }
    const fn queued(&self) -> bool {
        matches!(self.status, AgentStatus::Pending)
            && self.unstarted.is_some()
            && self.pending_completion.is_none()
            && self.quiet()
    }
    const fn announcing(&self) -> bool {
        use AgentStatus as S;
        matches!(self.status, S::Completed { .. } | S::Failed { .. })
            && self.pending_completion.is_some()
            && self.unstarted.is_none()
            && self.quiet()
    }
    const fn settled(&self) -> bool {
        use AgentStatus as S;
        matches!(
            self.status,
            S::Completed { .. } | S::Failed { .. } | S::Closed
        ) && !self.changing()
            && self.accepted_output.is_none()
            && self.unstarted.is_none()
            && self.in_flight_calls.is_empty()
            && self.in_flight_omitted == 0
    }
}

impl PersistedAgent {
    pub(super) fn expand(&mut self) {
        if std::mem::take(&mut self.output_in_status)
            && let AgentStatus::Completed { output } = &self.status
        {
            self.last_output = Some(output.clone());
        }
    }
    const fn running(&self) -> bool {
        use AgentStatus as S;
        !matches!(self.status, S::Closing | S::Closed)
            && (self.turn_in_flight
                || matches!(self.status, S::Running | S::Pending)
                || (matches!(self.status, S::Interrupted) && self.resume_attempts > 0))
    }
    pub(super) fn unmarked_spawning_turn(&self) -> Option<&str> {
        (self.descriptor.parent.is_none() && self.cancelled_revision.is_none() && self.running())
            .then_some(self.host_context.as_deref())
            .flatten()
    }
    pub(super) async fn hydrate(
        &mut self,
        store: &dyn SubagentStore,
        root: &str,
    ) -> IoResult<Option<JournalCheckpoint>> {
        let Some(key) = self.checkpoint_ref.take() else {
            return Ok(None);
        };
        let json = store.load_record(root, &key).await?;
        if !key_matches(&json, &key) {
            return Err(Error::other(format!(
                "subagent checkpoint {key} does not match its record"
            )));
        }
        let invalid =
            |e: serde_json::Error| Error::other(format!("invalid subagent checkpoint {key}: {e}"));
        let val: Value = serde_json::from_str(&json).map_err(invalid)?;
        if val.get("format").is_some() {
            let cp: SessionCheckpoint = serde_json::from_value(val).map_err(invalid)?;
            cp.validate().map_err(Error::other)?;
            self.checkpoint = Some(JournaledCheckpoint::Current(cp.clone()));
            return Ok(Some(JournalCheckpoint::stored(key, Some(cp))));
        }
        let rec: LegacyCheckpointRecord = serde_json::from_value(val).map_err(invalid)?;
        self.checkpoint = rec.checkpoint.map(JournaledCheckpoint::LegacyCodex);
        self.native_checkpoint = rec.native_checkpoint;
        Ok(None)
    }
    pub(super) fn snapshot(&self, lineage: &Lineage) -> IoResult<Option<SessionCheckpoint>> {
        if let Some(cp) = &self.checkpoint {
            return cp.checkpoint(lineage).map(Some);
        }
        Ok(self
            .native_checkpoint
            .clone()
            .map(|n| n.into_checkpoint(lineage))
            .transpose()?)
    }
}

pub(super) fn journaled_lineages(root: &str, agents: &[PersistedAgent]) -> Vec<Lineage> {
    let by_id: HashMap<_, _> = agents.iter().map(|a| (a.descriptor.id, a)).collect();
    let parent_of = |id| by_id.get(&id).and_then(|a| a.descriptor.parent);
    agents
        .iter()
        .map(|a| {
            let id = a.descriptor.id;
            let parent_sid = parent_of(id)
                .and_then(|p| by_id.get(&p))
                .map_or_else(|| root.to_owned(), |p| p.descriptor.session_id.clone());
            let (mut depth, mut cur) = (1, parent_of(id));
            while let Some(p) = cur
                && depth <= agents.len()
            {
                depth += 1;
                cur = parent_of(p);
            }
            let d = u32::try_from(depth).unwrap_or(u32::MAX);
            Lineage::new(root, Some(parent_sid), Origin::Subagent, d)
        })
        .collect()
}

const fn is_zero(v: &u32) -> bool {
    *v == 0
}

pub(super) fn restored_session(
    a: PersistedAgent,
    snap: Option<SessionCheckpoint>,
) -> IoResult<(ChildSession, bool, bool)> {
    let contract = OutputContract::compile(&a.output_schema)?;
    let bump = |n: u32| {
        n.checked_add(1)
            .ok_or_else(|| Error::other("subagent recovery attempt counter overflow"))
    };
    if let (Some(mut u), AgentStatus::Pending | AgentStatus::Interrupted) =
        (a.unstarted.clone(), &a.status)
    {
        u.restored = true;
        let rt = StoredRuntime::Unstarted(Arc::new(u));
        let mut s = ChildSession::restored(
            a.descriptor,
            a.host_context.map(Arc::from),
            a.status,
            contract,
            rt,
            a.next_instruction_revision,
            None,
        );
        (s.spawned, s.resume_attempts) = (a.spawned, bump(a.resume_attempts)?);
        return Ok((s, false, false));
    }
    let root_child = a.descriptor.parent.is_none();
    let journaled = snap.is_none() && a.checkpoint_ref.is_some();
    let recoverable = snap.is_some() || journaled;
    let terminal = matches!(a.status, AgentStatus::Closing | AgentStatus::Closed);
    let running = a.running();
    let accepted = running.then_some(a.accepted_output).flatten();
    let in_flight = running && accepted.is_none();
    let kept = (in_flight && a.keeps_result)
        .then(|| a.last_output.clone())
        .flatten();
    let status = if terminal {
        AgentStatus::Closed
    } else if in_flight && !recoverable {
        let base = "subagent could not be restored after a runtime restart: no portable checkpoint was available";
        let error = match in_flight_evidence(&a.in_flight_calls, a.in_flight_omitted) {
            Some(ev) => format!("{base}\n\n{ev}"),
            None => base.to_owned(),
        };
        AgentStatus::Failed { error }
    } else if in_flight {
        AgentStatus::Interrupted
    } else if let Some(output) = &accepted {
        AgentStatus::Completed {
            output: output.clone(),
        }
    } else {
        a.status
    };
    let resume = in_flight && recoverable;
    let rt = match snap {
        Some(s) => StoredRuntime::Checkpoint(Box::new(s)),
        None if journaled => StoredRuntime::Journaled,
        None => StoredRuntime::None,
    };
    let accepted_some = accepted.is_some();
    let last_out = accepted.or(a.last_output);
    let mut s = ChildSession::restored(
        a.descriptor,
        a.host_context.map(Arc::from),
        status,
        contract,
        rt,
        a.next_instruction_revision,
        last_out,
    );
    if let Some(task) = a.binding_task {
        s.binding_task = task;
    }
    s.resume_attempts = if resume { bump(a.resume_attempts)? } else { 0 };
    (
        s.usage,
        s.conversation,
        s.follow_up_output,
        s.waited,
        s.sent,
        s.spawned,
    ) = (a.usage, a.conversation, kept, a.waited, a.sent, a.spawned);
    let rev = a.accepted_revision.unwrap_or(a.next_instruction_revision);
    s.settled_revision = accepted_some.then_some(rev).or(a.settled_revision);
    if root_child {
        s.cancelled_revision = a.cancelled_revision;
        if accepted_some {
            s.settle_completion(rev);
        } else if a.pending_completion.is_some() {
            let (p, att, park) = (
                a.pending_completion,
                a.completion_attempt,
                a.completion_parked,
            );
            s.completion = Completion::journaled(p, att, park);
        }
    }
    if in_flight {
        (s.in_flight_calls, s.in_flight_omitted) = (a.in_flight_calls, a.in_flight_omitted);
    }
    Ok((s, resume, !recoverable && !terminal))
}
