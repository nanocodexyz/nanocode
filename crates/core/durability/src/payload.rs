use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    ops::Range,
    sync::{Arc, OnceLock},
};

use nanocode_sync::{OrdMap, SharedStr};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};

use crate::{
    Error, PayloadPart, Result, StateReader, StateStore, StoreError, StoreFuture, StoreRecord,
};

pub(crate) const INLINE_BYTES: usize = 16 * 1024;
const STEP_INLINE_BYTES: usize = 1024;
const CHUNK_MIN: usize = 2 * 1024;
const CHUNK_AVG: usize = 8 * 1024;
const CHUNK_MAX: usize = 32 * 1024;
const CHUNK_MASK_SMALL: u64 = !(u64::MAX >> 15);
const CHUNK_MASK_LARGE: u64 = !(u64::MAX >> 11);
const MANIFEST_PREFIX: char = '%';
const SHA256_MANIFEST_PREFIX: char = '#';
const TREE_PREFIX: char = '^';
const KEY_PREFIX: &str = "b3:";
const HASH_HEX: usize = 64;
const SPLICED_PREFIX: char = '&';
const SPLICE_SEPARATOR: char = ',';
const SPLICE_END: char = ';';
const GEAR: [u64; 256] = gear_table();

fn inv(msg: impl Into<String>) -> Error {
    Error::InvalidState(msg.into())
}

const fn gear_table() -> [u64; 256] {
    let (mut table, mut state, mut i) = ([0_u64; 256], 0x6e61_6e6f_636f_6465_u64, 0);
    while i < 256 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut v = state;
        v = (v ^ (v >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        v = (v ^ (v >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        table[i] = v ^ (v >> 31);
        i += 1;
    }
    table
}

fn chunk_end(content: &str) -> usize {
    let bytes = content.as_bytes();
    let len = bytes.len();
    if len <= CHUNK_MIN * 2 {
        return len;
    }
    let (limit, normal) = (len.min(CHUNK_MAX), len.min(CHUNK_AVG));
    let (mut hash, mut i, mut cut) = (0_u64, CHUNK_MIN, limit);
    while i < limit {
        hash = (hash << 1).wrapping_add(GEAR[bytes[i] as usize]);
        let mask = if i < normal {
            CHUNK_MASK_SMALL
        } else {
            CHUNK_MASK_LARGE
        };
        if hash & mask == 0 {
            cut = i + 1;
            break;
        }
        i += 1;
    }
    content.ceil_char_boundary(cut)
}

fn chunk_key(hash: &str) -> String {
    format!("c:{hash}")
}

#[derive(Clone, Debug)]
pub struct EncodedPayload {
    body: Body,
    closure: Option<Arc<Closure>>,
}

#[derive(Clone, Debug, Default)]
struct Closure {
    pending: Box<[StoreRecord]>,
    children: Box<[EncodedPayload]>,
}

#[derive(Clone, Debug)]
enum Body {
    Reference(Arc<str>),
    Content {
        json: Text,
        keyed: Arc<OnceLock<Keyed>>,
    },
}

#[derive(Clone, Debug)]
enum Text {
    Json(Arc<str>),
    Record(Arc<str>),
    Slice(SharedStr),
}

impl Text {
    fn json(&self) -> &str {
        match self {
            Self::Json(j) => j,
            Self::Record(r) => &r[1..],
            Self::Slice(s) => s.as_str(),
        }
    }

    fn chunk(&self, r: Range<usize>) -> crate::Text {
        match self {
            Self::Json(j) => crate::Text::slice(j, r),
            Self::Record(rec) => crate::Text::slice(rec, r.start + 1..r.end + 1),
            Self::Slice(s) => {
                let off = s.range().start;
                crate::Text::slice(s.owner(), r.start + off..r.end + off)
            }
        }
    }
}

#[derive(Clone, Debug)]
struct Keyed {
    key: Arc<str>,
    whole: bool,
}

impl Serialize for EncodedPayload {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(self.key())
    }
}

impl<'de> Deserialize<'de> for EncodedPayload {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let key = <Cow<'_, str> as Deserialize>::deserialize(d)?;
        Ok(Self::by_key(&key))
    }
}

struct Layout {
    hashes: String,
    ends: Vec<usize>,
    nodes: Vec<(String, String)>,
    root: String,
}

impl Layout {
    fn of(content: &str) -> Self {
        let mut hashes = String::with_capacity(content.len() / CHUNK_MIN * HASH_HEX);
        let mut ends = Vec::with_capacity(content.len() / CHUNK_AVG + 1);
        let mut off = 0;
        while off < content.len() {
            let end = off + chunk_end(&content[off..]);
            assert!(end > off && content.is_char_boundary(end));
            hashes.push_str(&content_hash(&content[off..end]));
            ends.push(end);
            off = end;
        }
        assert_eq!(off, content.len());
        assert_eq!(hashes.len(), ends.len() * HASH_HEX);
        let mut nodes = Vec::new();
        let root = manifest_tree(MANIFEST_PREFIX, &hashes, &mut nodes);
        Self {
            hashes,
            ends,
            nodes,
            root,
        }
    }

    fn hash(&self, index: usize) -> &str {
        &self.hashes[index * HASH_HEX..(index + 1) * HASH_HEX]
    }
}

fn manifest_tree(prefix: char, hashes: &str, nodes: &mut Vec<(String, String)>) -> String {
    if 1 + hashes.len() < INLINE_BYTES {
        return format!("{prefix}{hashes}");
    }
    assert!(hashes.len().is_multiple_of(HASH_HEX));
    let (mut parents, mut group, mut count) = (String::new(), String::from(prefix), 0);
    let mut flush = |group: &mut String, parents: &mut String| {
        let text = std::mem::replace(group, String::from(prefix));
        let hash = content_hash(&text);
        parents.push_str(&hash);
        nodes.push((hash, text));
    };
    for hash in hashes.as_bytes().chunks(HASH_HEX) {
        let hash = std::str::from_utf8(hash).expect("a payload manifest hash is hex");
        group.push_str(hash);
        count += 1;
        let cut = u32::from_str_radix(&hash[..8], 16)
            .is_ok_and(|v| v % (CHUNK_AVG / HASH_HEX) as u32 == 0);
        if count >= CHUNK_MAX / HASH_HEX || (count >= CHUNK_MIN / HASH_HEX && cut) {
            flush(&mut group, &mut parents);
            count = 0;
        }
    }
    if count > 0 {
        flush(&mut group, &mut parents);
    }
    manifest_tree(TREE_PREFIX, &parents, nodes)
}

fn keyed(json: &str) -> Keyed {
    let whole = json.len() < INLINE_BYTES;
    let key = if whole {
        record_key(json)
    } else {
        record_key(&Layout::of(json).root)
    };
    Keyed {
        key: key.into(),
        whole,
    }
}

impl EncodedPayload {
    pub const SHARED_BYTES_MIN: usize = STEP_INLINE_BYTES;

    pub fn key(&self) -> &str {
        self.shared_key()
    }

    pub fn keyed_by_whole_hash(&self) -> bool {
        match &self.body {
            Body::Reference(_) => false,
            Body::Content { json, keyed } => keyed
                .get()
                .map_or_else(|| json.json().len() < INLINE_BYTES, |k| k.whole),
        }
    }

    fn shared_key(&self) -> &Arc<str> {
        match &self.body {
            Body::Reference(key) => key,
            Body::Content { json, keyed } => &keyed.get_or_init(|| self::keyed(json.json())).key,
        }
    }

    fn content(&self) -> Option<&str> {
        match &self.body {
            Body::Reference(_) => None,
            Body::Content { json, .. } => Some(json.json()),
        }
    }

    const fn of(body: Body) -> Self {
        Self {
            body,
            closure: None,
        }
    }

    pub fn matches_key(&self, key: &str) -> bool {
        self.key() == key || self.content().is_some_and(|c| key_matches(key, c))
    }

    pub fn is_key(value: &str) -> bool {
        let hash = value.strip_prefix(KEY_PREFIX).unwrap_or(value);
        hash.len() == HASH_HEX && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    pub fn references(json: &str) -> impl Iterator<Item = &str> {
        json.match_indices(KEY_PREFIX).filter_map(|(at, _)| {
            json.get(at..at + KEY_PREFIX.len() + HASH_HEX)
                .filter(|k| Self::is_key(k))
        })
    }

    fn direct_json(record: &str) -> Option<&str> {
        record
            .strip_prefix('=')
            .or_else(|| spliced_parts(record).ok().map(|(_, json)| json))
    }

    pub fn assembled<'a>(
        record: &'a str,
        chunk: &dyn Fn(&str) -> Option<&'a str>,
    ) -> Option<Cow<'a, str>> {
        match Self::direct_json(record) {
            Some(json) => Some(Cow::Borrowed(json)),
            None => manifest(record, chunk).map(Cow::Owned),
        }
    }

    pub fn assembled_references<'a>(
        record: &'a str,
        chunk: &dyn Fn(&str) -> Option<&'a str>,
        visit: &mut dyn FnMut(&str),
    ) -> Option<()> {
        match Self::direct_json(record) {
            Some(json) => {
                Self::references(json).for_each(visit);
                Some(())
            }
            None => manifest_references(record, chunk, visit),
        }
    }

    pub fn is_layout_key(key: &str) -> bool {
        key.strip_prefix(KEY_PREFIX)
            .or_else(|| key.strip_prefix("c:"))
            .is_some_and(Self::is_key)
    }

    pub fn verify_record(key: &str, value: &str) -> Result<()> {
        let bad = |detail: &str| Err(inv(format!("record {key} {detail}")));
        if let Some(hash) = key.strip_prefix(KEY_PREFIX) {
            let content = match value.strip_prefix('=') {
                Some(c) => c,
                None if value.starts_with([MANIFEST_PREFIX, TREE_PREFIX]) => {
                    check_hashes(&value[1..])?;
                    value
                }
                None => return bad("is neither an inline payload nor a chunk manifest"),
            };
            if content.len() >= INLINE_BYTES {
                return bad("is larger than an inline payload or manifest can be");
            }
            return if content_hash(content) == hash {
                Ok(())
            } else {
                bad("does not hold the content its key names")
            };
        }
        if let Some(hash) = key.strip_prefix("c:") {
            if value.len() > CHUNK_MAX + char::MAX_LEN_UTF8 - 1 {
                return bad("is larger than a payload chunk can be");
            }
            return if content_hash(value) == hash {
                Ok(())
            } else {
                bad("does not hold the content its key names")
            };
        }
        if !Self::is_key(key) {
            return bad("is not a content-addressed record");
        }
        match value.strip_prefix('=') {
            Some(c) if sha256_key(c) == key => Ok(()),
            Some(_) => bad("does not hold the content its key names"),
            None => bad(
                "is a chunked payload of an earlier build, whose parts cannot be verified on their own",
            ),
        }
    }

    pub fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Self> {
        let mut rec = vec![b'='];
        serde_json::to_writer(&mut rec, value).map_err(Error::InvalidPayload)?;
        let rec = String::from_utf8(rec).map_err(|e| inv(format!("encoded payload {e}")))?;
        Self::from_record(rec.into())
    }

    pub fn from_json(json: Arc<str>) -> Self {
        Self::of(Body::Content {
            json: Text::Json(json),
            keyed: Arc::default(),
        })
    }

    pub fn from_shared(json: SharedStr) -> Self {
        match json.into_whole() {
            Ok(j) => Self::from_json(j),
            Err(j) if j.owner().len() == j.len() + 1 && j.owner().starts_with('=') => {
                Self::of(Body::Content {
                    json: Text::Record(Arc::clone(j.owner())),
                    keyed: Arc::default(),
                })
            }
            Err(j) => Self::from_json(Arc::from(j.as_str())),
        }
    }

    pub fn from_slice(json: SharedStr) -> Self {
        match json.into_whole() {
            Ok(j) => Self::from_json(j),
            Err(j) => Self::of(Body::Content {
                json: Text::Slice(j),
                keyed: Arc::default(),
            }),
        }
    }

    pub fn from_record(record: Arc<str>) -> Result<Self> {
        if !record.starts_with('=') {
            return Err(inv("an inline payload record must start with ="));
        }
        Ok(Self::of(Body::Content {
            json: Text::Record(record),
            keyed: Arc::default(),
        }))
    }

    pub fn keyed(key: Arc<str>, json: Arc<str>) -> Self {
        Self::of(Body::Content {
            json: Text::Json(json),
            keyed: Arc::new(OnceLock::from(Keyed { key, whole: false })),
        })
    }

    pub fn by_key(key: &str) -> Self {
        Self::of(Body::Reference(key.into()))
    }

    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    pub fn from_key(key: &str) -> Self {
        Self::by_key(key)
    }

    pub fn decode<T: DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_str(self.json()?).map_err(Error::InvalidPayload)
    }

    pub fn json(&self) -> Result<&str> {
        self.content()
            .ok_or_else(|| inv("resolve the payload through its durable session before reading it"))
    }

    pub fn shared(&self) -> Result<SharedStr> {
        match &self.body {
            Body::Content {
                json: Text::Json(j),
                ..
            } => Ok(SharedStr::new(Arc::clone(j))),
            Body::Content {
                json: Text::Record(r),
                ..
            } => SharedStr::suffix(Arc::clone(r), 1)
                .ok_or_else(|| inv("invalid inline payload record")),
            Body::Content {
                json: Text::Slice(s),
                ..
            } => Ok(s.clone()),
            Body::Reference(_) => self.json().map(SharedStr::from),
        }
    }

    #[doc(hidden)]
    #[must_use]
    pub fn content_held_beyond(&self, holders: usize) -> bool {
        match &self.body {
            Body::Content {
                json: Text::Json(t) | Text::Record(t),
                ..
            } => Arc::strong_count(t) > holders,
            Body::Content {
                json: Text::Slice(s),
                ..
            } => Arc::strong_count(s.owner()) > holders,
            Body::Reference(_) => false,
        }
    }

    pub fn shared_json(&self) -> Result<Arc<str>> {
        match &self.body {
            Body::Content {
                json: Text::Json(j),
                ..
            } => Ok(Arc::clone(j)),
            _ => self.json().map(Arc::from),
        }
    }

    pub fn reference(&self) -> Self {
        Self::of(Body::Reference(Arc::clone(self.shared_key())))
    }

    pub fn with_records(mut self, records: Vec<StoreRecord>) -> Self {
        Arc::make_mut(self.closure.get_or_insert_with(Default::default)).pending = records.into();
        self
    }

    pub fn with_payloads(mut self, payloads: Vec<Self>) -> Self {
        Arc::make_mut(self.closure.get_or_insert_with(Default::default)).children = payloads.into();
        self
    }

    pub fn stage(&mut self, records: &mut Vec<StoreRecord>) {
        self.stage_unless(records, &|_| false);
    }

    pub fn stage_unless(&mut self, records: &mut Vec<StoreRecord>, known: &dyn Fn(&str) -> bool) {
        self.stage_tree(records, known);
        self.body = Body::Reference(Arc::clone(self.shared_key()));
        self.closure = None;
    }

    fn stage_tree(&self, records: &mut Vec<StoreRecord>, known: &dyn Fn(&str) -> bool) {
        if !self.stages() || known(self.key()) {
            return;
        }
        self.stage_closure(records, known);
        let Body::Content { json: content, .. } = &self.body else {
            return;
        };
        if content.json().len() < INLINE_BYTES || !self.key().starts_with(KEY_PREFIX) {
            let value = match content {
                Text::Record(r) => Arc::clone(r),
                _ => Arc::from(format!("={}", content.json())),
            };
            records.push(StoreRecord {
                key: self.key().to_owned(),
                value: value.into(),
            });
            return;
        }
        let layout = Layout::of(content.json());
        let mut off = 0;
        for (i, &end) in layout.ends.iter().enumerate() {
            let key = chunk_key(layout.hash(i));
            if !known(&key) {
                let value = content.chunk(off..end);
                assert_eq!(value.len(), end - off);
                records.push(StoreRecord { key, value });
            }
            off = end;
        }
        for (hash, text) in &layout.nodes {
            let key = chunk_key(hash);
            if !known(&key) {
                records.push(StoreRecord {
                    key,
                    value: text.as_str().into(),
                });
            }
        }
        records.push(StoreRecord {
            key: self.key().to_owned(),
            value: layout.root.as_str().into(),
        });
    }

    fn inline_within(&self, limit: usize) -> Option<&str> {
        let Body::Content { json, keyed } = &self.body else {
            return None;
        };
        let j = json.json();
        (j.len() < limit && keyed.get().is_none_or(|k| k.key.starts_with(KEY_PREFIX))).then_some(j)
    }

    pub(crate) fn is_step_inline(&self) -> bool {
        self.inline_within(STEP_INLINE_BYTES).is_some()
    }

    pub(crate) fn is_head_inline(&self) -> bool {
        self.inline_within(INLINE_BYTES).is_some()
    }

    pub(crate) const fn stages(&self) -> bool {
        self.closure.is_some() || matches!(self.body, Body::Content { .. })
    }

    pub(crate) fn stages_step(&self) -> bool {
        self.closure.is_some()
            || matches!(self.body, Body::Content { .. }) && !self.is_step_inline()
    }

    pub(crate) fn stages_head(&self) -> bool {
        self.closure.is_some()
            || matches!(self.body, Body::Content { .. }) && !self.is_head_inline()
    }

    pub(crate) fn stage_step_unless(
        &mut self,
        records: &mut Vec<StoreRecord>,
        known: &dyn Fn(&str) -> bool,
    ) {
        self.stage_inline_unless(STEP_INLINE_BYTES, records, known);
    }

    pub(crate) fn stage_head_unless(
        &mut self,
        records: &mut Vec<StoreRecord>,
        known: &dyn Fn(&str) -> bool,
    ) {
        self.stage_inline_unless(INLINE_BYTES, records, known);
    }

    fn stage_inline_unless(
        &mut self,
        limit: usize,
        records: &mut Vec<StoreRecord>,
        known: &dyn Fn(&str) -> bool,
    ) {
        if self.inline_within(limit).is_none() {
            self.stage_unless(records, known);
            return;
        }
        self.stage_closure(records, known);
        self.closure = None;
    }

    fn stage_closure(&self, records: &mut Vec<StoreRecord>, known: &dyn Fn(&str) -> bool) {
        let Some(closure) = &self.closure else {
            return;
        };
        records.extend(closure.pending.iter().filter(|r| !known(&r.key)).cloned());
        for child in &closure.children {
            child.stage_tree(records, known);
        }
    }

    pub async fn load(&self, store: &mut dyn StateStore, state_id: &str) -> Result<Self> {
        self.load_noting(store, state_id, &mut HashSet::new()).await
    }

    pub async fn load_noting(
        &self,
        store: &mut dyn StateStore,
        state_id: &str,
        read: &mut HashSet<String>,
    ) -> Result<Self> {
        Self::fetch_one(self, &mut Noting { store, read }, state_id).await
    }

    pub async fn read(&self, reader: &mut dyn StateReader, state_id: &str) -> Result<Self> {
        Self::fetch_one(self, reader, state_id).await
    }

    pub async fn read_many(
        values: &[Self],
        reader: &mut dyn StateReader,
        state_id: &str,
    ) -> Result<Vec<Self>> {
        Self::fetch_many(values, reader, state_id).await
    }

    pub async fn load_many(
        values: &[Self],
        store: &mut dyn StateStore,
        state_id: &str,
    ) -> Result<Vec<Self>> {
        Self::load_many_noting(values, store, state_id, &mut HashSet::new()).await
    }

    pub async fn load_many_noting(
        values: &[Self],
        store: &mut dyn StateStore,
        state_id: &str,
        read: &mut HashSet<String>,
    ) -> Result<Vec<Self>> {
        Self::fetch_many(values, &mut Noting { store, read }, state_id).await
    }

    async fn fetch_one<S: RecordSource + ?Sized>(
        value: &Self,
        source: &mut S,
        state_id: &str,
    ) -> Result<Self> {
        if value.content().is_some() {
            return Ok(value.clone());
        }
        Self::fetch_many(std::slice::from_ref(value), source, state_id)
            .await?
            .pop()
            .ok_or_else(|| inv("record batch length mismatch"))
    }

    async fn fetch_many<S: RecordSource + ?Sized>(
        values: &[Self],
        source: &mut S,
        state_id: &str,
    ) -> Result<Vec<Self>> {
        if values.is_empty() {
            return Ok(Vec::new());
        }
        if values.iter().any(|v| v.content().is_some()) {
            let missing: Vec<_> = values
                .iter()
                .filter(|v| v.content().is_none())
                .cloned()
                .collect();
            let mut loaded = Box::pin(Self::fetch_many(&missing, source, state_id))
                .await?
                .into_iter();
            return values
                .iter()
                .map(|v| match v.content() {
                    Some(_) => Ok(v.clone()),
                    None => loaded
                        .next()
                        .ok_or_else(|| inv("record batch length mismatch")),
                })
                .collect();
        }
        let keys: Vec<_> = values.iter().map(|v| v.key().to_owned()).collect();
        let records = source.records(state_id, &keys).await?;
        if records.len() != values.len() {
            return Err(inv("record batch length mismatch"));
        }
        let records = values
            .iter()
            .zip(records)
            .map(|(v, r)| {
                r.ok_or_else(|| Error::missing_payload(PayloadPart::Record, v.key(), None))
            })
            .collect::<Result<Vec<_>>>()?;
        Self::load_records(values, source, state_id, records).await
    }

    pub async fn manifests_by_content(
        store: &mut dyn StateStore,
        state_id: &str,
    ) -> Result<HashMap<String, String>> {
        let mut manifests = HashMap::new();
        for key in store.list_records(state_id).await? {
            if !key.starts_with(KEY_PREFIX) {
                continue;
            }
            let Some(rec) = store.read_record(state_id, &key).await? else {
                continue;
            };
            if !rec.starts_with([MANIFEST_PREFIX, TREE_PREFIX]) {
                continue;
            }
            let mut read = HashSet::new();
            let payload = Self::load_records(
                &[Self::by_key(&key)],
                &mut Noting {
                    store: &mut *store,
                    read: &mut read,
                },
                state_id,
                vec![rec.into()],
            )
            .await?
            .pop()
            .ok_or_else(|| inv("record batch length mismatch"))?;
            manifests.insert(record_key(payload.json()?), key);
        }
        Ok(manifests)
    }

    pub(crate) async fn reachable<S: StateStore + ?Sized>(
        head: &str,
        staged: &OrdMap<String, Arc<str>>,
        store: &mut S,
        state_id: &str,
    ) -> Result<HashSet<String>> {
        let (mut reached, mut queued, mut level) = (HashSet::new(), HashSet::new(), Vec::new());
        let follow = |json: &str, queued: &mut HashSet<String>, level: &mut Vec<Self>| {
            for key in Self::references(json) {
                if staged.contains_key(key) && queued.insert(key.to_owned()) {
                    level.push(Self::by_key(key));
                }
            }
        };
        follow(head, &mut queued, &mut level);
        while !level.is_empty() {
            let mut src = Overlay {
                staged,
                store: &mut *store,
                reached: &mut reached,
            };
            let loaded = Self::fetch_many(&level, &mut src, state_id).await?;
            level.clear();
            for p in &loaded {
                follow(p.json()?, &mut queued, &mut level);
            }
        }
        Ok(reached)
    }

    async fn load_records<S: RecordSource + ?Sized>(
        values: &[Self],
        store: &mut S,
        state_id: &str,
        records: Vec<Arc<str>>,
    ) -> Result<Vec<Self>> {
        let mut pending = Vec::with_capacity(values.len());
        for (v, rec) in values.iter().zip(&records) {
            pending.push(if rec.starts_with('=') {
                Assembly::Inline
            } else if rec.starts_with([MANIFEST_PREFIX, TREE_PREFIX]) {
                if record_key(rec) != v.key() {
                    return Err(inv(format!(
                        "payload manifest checksum mismatch {}",
                        v.key()
                    )));
                }
                Assembly::Tree(vec![Arc::clone(rec)])
            } else if let Some(hashes) = rec.strip_prefix(SHA256_MANIFEST_PREFIX) {
                Assembly::Leaves(hashes.to_owned(), false)
            } else {
                Assembly::Assembled(v.numbered_chunks(store, state_id, rec).await?.into())
            });
        }
        Self::resolve_trees(values, store, state_id, &mut pending).await?;
        Self::assemble(values, store, state_id, &mut pending).await?;
        let mut loaded = Vec::with_capacity(values.len());
        for ((v, rec), asm) in values.iter().zip(&records).zip(pending) {
            let (content, verified, json) = match asm {
                Assembly::Inline => (&rec[1..], false, Text::Record(Arc::clone(rec))),
                Assembly::Assembled(c) => {
                    if !key_matches(v.key(), &c) {
                        return Err(inv(format!("payload record checksum mismatch {}", v.key())));
                    }
                    ("", true, Text::Json(c))
                }
                Assembly::Verified(c) => ("", true, Text::Json(c)),
                Assembly::Tree(_) | Assembly::Leaves(..) => {
                    return Err(inv("invalid payload chunk manifest"));
                }
            };
            if !verified && !key_matches(v.key(), content) {
                return Err(inv(format!("payload record checksum mismatch {}", v.key())));
            }
            loaded.push(Self::of(Body::Content {
                json,
                keyed: Arc::new(OnceLock::from(Keyed {
                    key: Arc::clone(v.shared_key()),
                    whole: false,
                })),
            }));
        }
        Ok(loaded)
    }

    async fn numbered_chunks<S: RecordSource + ?Sized>(
        &self,
        store: &mut S,
        state_id: &str,
        record: &str,
    ) -> Result<String> {
        let count: usize = record
            .strip_prefix('+')
            .ok_or_else(|| inv("invalid payload record"))?
            .parse()
            .map_err(|_| inv("invalid payload record count"))?;
        let mut content = String::new();
        for i in 0..count {
            let key = format!("{}/{i}", self.key());
            let chunk = store
                .records(state_id, std::slice::from_ref(&key))
                .await?
                .pop()
                .flatten()
                .ok_or_else(|| Error::missing_payload(PayloadPart::Chunk, key, None))?;
            content.push_str(&chunk);
        }
        Ok(content)
    }

    async fn resolve_trees<S: RecordSource + ?Sized>(
        values: &[Self],
        store: &mut S,
        state_id: &str,
        pending: &mut [Assembly],
    ) -> Result<()> {
        loop {
            let (mut keys, mut owners) = (Vec::new(), Vec::new());
            for (idx, asm) in pending.iter_mut().enumerate() {
                let Assembly::Tree(level) = asm else { continue };
                let leaves = level.iter().all(|t| t.starts_with(MANIFEST_PREFIX));
                if !leaves && !level.iter().all(|t| t.starts_with(TREE_PREFIX)) {
                    return Err(inv(format!(
                        "payload manifest tree mixes levels {}",
                        values[idx].key()
                    )));
                }
                let hashes: String = level.iter().map(|t| &t[1..]).collect();
                check_hashes(&hashes)?;
                if leaves {
                    *asm = Assembly::Leaves(hashes, true);
                    continue;
                }
                level.clear();
                for h in hashes.as_bytes().chunks(HASH_HEX) {
                    let h = std::str::from_utf8(h).unwrap_or_default();
                    keys.push(chunk_key(h));
                    owners.push((idx, h.to_owned()));
                }
            }
            if keys.is_empty() {
                return Ok(());
            }
            let children = store.records(state_id, &keys).await?;
            if children.len() != keys.len() {
                return Err(inv("record batch length mismatch"));
            }
            for ((key, child), (idx, hash)) in keys.iter().zip(children).zip(owners) {
                let owner_key = values[idx].key();
                let child = child.ok_or_else(|| {
                    Error::missing_payload(
                        PayloadPart::Manifest,
                        key.as_str(),
                        Some(owner_key.to_owned()),
                    )
                })?;
                if content_hash(&child) != hash {
                    return Err(inv(format!(
                        "payload manifest checksum mismatch {key} of {owner_key}"
                    )));
                }
                if let Assembly::Tree(level) = &mut pending[idx] {
                    level.push(child);
                }
            }
        }
    }

    async fn assemble<S: RecordSource + ?Sized>(
        values: &[Self],
        store: &mut S,
        state_id: &str,
        pending: &mut [Assembly],
    ) -> Result<()> {
        let (mut keys, mut owners) = (Vec::new(), Vec::new());
        for (idx, asm) in pending.iter().enumerate() {
            let Assembly::Leaves(hashes, _) = asm else {
                continue;
            };
            check_hashes(hashes)?;
            for chunk in 0..hashes.len() / HASH_HEX {
                keys.push(chunk_key(&hashes[chunk * HASH_HEX..(chunk + 1) * HASH_HEX]));
                owners.push((idx, chunk));
            }
        }
        if keys.is_empty() {
            return Ok(());
        }
        let chunks = store.records(state_id, &keys).await?;
        if chunks.len() != keys.len() {
            return Err(inv("record batch length mismatch"));
        }
        let (mut content, mut current) = (String::new(), None);
        for ((key, chunk), (idx, pos)) in keys.iter().zip(chunks).zip(owners) {
            if current != Some(idx) {
                if let Some(done) = current {
                    finish(&mut pending[done], std::mem::take(&mut content));
                }
                current = Some(idx);
            }
            let owner_key = values[idx].key();
            let chunk = chunk.ok_or_else(|| {
                Error::missing_payload(PayloadPart::Chunk, key.as_str(), Some(owner_key.to_owned()))
            })?;
            if let Assembly::Leaves(hashes, true) = &pending[idx]
                && content_hash(&chunk) != hashes[pos * HASH_HEX..(pos + 1) * HASH_HEX]
            {
                return Err(inv(format!(
                    "payload chunk checksum mismatch {key} of {owner_key}"
                )));
            }
            content.push_str(&chunk);
        }
        if let Some(done) = current {
            finish(&mut pending[done], content);
        }
        Ok(())
    }

    #[must_use]
    pub fn shared_value(literal: &str) -> Option<(String, String)> {
        shared_literal(literal).then(|| (record_key(literal), format!("={literal}")))
    }

    #[must_use]
    pub fn shareable(record: &str) -> Vec<String> {
        let Some(json) = record.strip_prefix('=') else {
            return Vec::new();
        };
        string_literals(json)
            .filter(|r| shared_literal(&json[r.clone()]))
            .map(|r| record_key(&json[r]))
            .collect()
    }

    #[must_use]
    pub fn splice(record: &str, held: &dyn Fn(&str) -> bool) -> Option<String> {
        let json = record.strip_prefix('=')?;
        let (mut spliced, mut offsets, mut last) =
            (String::with_capacity(json.len()), String::new(), 0);
        for r in string_literals(json) {
            let lit = &json[r.clone()];
            if r.len() == json.len() || !shared_literal(lit) {
                continue;
            }
            let key = record_key(lit);
            if !held(&key) {
                continue;
            }
            spliced.push_str(&json[last..r.start]);
            if !offsets.is_empty() {
                offsets.push(SPLICE_SEPARATOR);
            }
            offsets.push_str(&spliced.len().to_string());
            spliced.push('"');
            spliced.push_str(&key);
            spliced.push('"');
            last = r.end;
        }
        if offsets.is_empty() {
            return None;
        }
        spliced.push_str(&json[last..]);
        Some(format!("{SPLICED_PREFIX}{offsets}{SPLICE_END}{spliced}"))
    }

    #[must_use]
    pub fn is_spliced(record: &str) -> bool {
        record.starts_with(SPLICED_PREFIX)
    }

    pub fn spliced_keys(record: &str) -> Result<Vec<&str>> {
        let (offsets, json) = spliced_parts(record)?;
        splice_offsets(offsets)
            .map(|off| splice_placeholder(json, off?))
            .collect()
    }

    pub fn unspliced<'a>(record: &str, shared: &dyn Fn(&str) -> Option<&'a str>) -> Result<String> {
        let (offsets, json) = spliced_parts(record)?;
        let (mut whole, mut last) = (String::with_capacity(1 + json.len()), 0);
        whole.push('=');
        for off in splice_offsets(offsets) {
            let off = off?;
            if off < last {
                return Err(inv(format!(
                    "a spliced payload offset {off} goes backwards"
                )));
            }
            let key = splice_placeholder(json, off)?;
            let val = shared(key)
                .ok_or_else(|| inv(format!("a spliced payload's shared value {key} is missing")))?;
            let lit = val
                .strip_prefix('=')
                .ok_or_else(|| inv(format!("shared value {key} is not an inline payload")))?;
            if record_key(lit) != key {
                return Err(inv(format!(
                    "shared value {key} does not hold the content its key names"
                )));
            }
            whole.push_str(&json[last..off]);
            whole.push_str(lit);
            last = off + key.len() + 2;
        }
        whole.push_str(&json[last..]);
        Ok(whole)
    }
}

fn finish(asm: &mut Assembly, content: String) {
    if let Assembly::Leaves(_, verified) = asm {
        let c = Arc::from(content);
        *asm = if *verified {
            Assembly::Verified(c)
        } else {
            Assembly::Assembled(c)
        };
    }
}

enum Assembly {
    Inline,
    Tree(Vec<Arc<str>>),
    Leaves(String, bool),
    Assembled(Arc<str>),
    Verified(Arc<str>),
}

fn manifest_node(record: &str) -> Option<(bool, &str)> {
    let leaves = record.starts_with(MANIFEST_PREFIX);
    if !leaves && !record.starts_with(TREE_PREFIX) {
        return None;
    }
    let hashes = &record[1..];
    check_hashes(hashes).ok()?;
    Some((leaves, hashes))
}

fn manifest<'a>(record: &'a str, chunk: &dyn Fn(&str) -> Option<&'a str>) -> Option<String> {
    let (leaves, hashes) = manifest_node(record)?;
    let mut out = String::new();
    for h in hashes.as_bytes().chunks(HASH_HEX) {
        let piece = chunk(&chunk_key(std::str::from_utf8(h).ok()?))?;
        if leaves {
            out.push_str(piece);
        } else {
            out.push_str(&manifest(piece, chunk)?);
        }
    }
    Some(out)
}

fn manifest_references<'a>(
    record: &'a str,
    chunk: &dyn Fn(&str) -> Option<&'a str>,
    visit: &mut dyn FnMut(&str),
) -> Option<()> {
    let key_bytes = KEY_PREFIX.len() + HASH_HEX;
    let (mut window, mut tail, mut nodes) =
        (String::new(), String::new(), vec![manifest_node(record)?]);
    while let Some((leaves, hashes)) = nodes.pop() {
        let Some((hash, rest)) = hashes.split_at_checked(HASH_HEX) else {
            continue;
        };
        if !rest.is_empty() {
            nodes.push((leaves, rest));
        }
        let piece = chunk(&chunk_key(hash))?;
        if !leaves {
            nodes.push(manifest_node(piece)?);
            continue;
        }
        window.clear();
        window.push_str(&tail);
        window.push_str(piece);
        EncodedPayload::references(&window).for_each(&mut *visit);
        let mut start = window.len().saturating_sub(key_bytes - 1);
        while !window.is_char_boundary(start) {
            start += 1;
        }
        tail.clear();
        tail.push_str(&window[start..]);
        assert!(tail.len() < key_bytes);
    }
    Some(())
}

fn check_hashes(hashes: &str) -> Result<()> {
    if hashes.is_empty()
        || !hashes.len().is_multiple_of(HASH_HEX)
        || !hashes.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(inv("invalid payload chunk manifest"));
    }
    Ok(())
}

trait RecordSource {
    fn records<'a>(
        &'a mut self,
        state_id: &'a str,
        keys: &'a [String],
    ) -> StoreFuture<'a, std::result::Result<Vec<Option<Arc<str>>>, StoreError>>;
}

struct Noting<'a, 'store> {
    store: &'a mut (dyn StateStore + 'store),
    read: &'a mut HashSet<String>,
}

impl RecordSource for Noting<'_, '_> {
    fn records<'a>(
        &'a mut self,
        state_id: &'a str,
        keys: &'a [String],
    ) -> StoreFuture<'a, std::result::Result<Vec<Option<Arc<str>>>, StoreError>> {
        Box::pin(async move {
            crate::sim::record_read();
            let records = self.store.read_shared_records(state_id, keys).await?;
            for (k, r) in keys.iter().zip(&records) {
                if r.is_some() {
                    self.read.insert(k.clone());
                }
            }
            Ok(records)
        })
    }
}

struct Overlay<'a, S: ?Sized> {
    staged: &'a OrdMap<String, Arc<str>>,
    store: &'a mut S,
    reached: &'a mut HashSet<String>,
}

impl<S: StateStore + ?Sized> RecordSource for Overlay<'_, S> {
    fn records<'a>(
        &'a mut self,
        state_id: &'a str,
        keys: &'a [String],
    ) -> StoreFuture<'a, std::result::Result<Vec<Option<Arc<str>>>, StoreError>> {
        Box::pin(async move {
            let missing: Vec<_> = keys
                .iter()
                .filter(|k| !self.staged.contains_key(*k))
                .cloned()
                .collect();
            let read = if missing.is_empty() {
                Vec::new()
            } else {
                crate::sim::record_read();
                self.store.read_shared_records(state_id, &missing).await?
            };
            if read.len() != missing.len() {
                return Err(StoreError::Backend(format!(
                    "store answered {} of {} record reads",
                    read.len(),
                    missing.len()
                )));
            }
            let mut read = read.into_iter();
            Ok(keys
                .iter()
                .map(|k| match self.staged.get(k) {
                    Some(v) => {
                        self.reached.insert(k.clone());
                        Some(Arc::clone(v))
                    }
                    None => read.next().flatten(),
                })
                .collect())
        })
    }
}

impl RecordSource for dyn StateReader + '_ {
    fn records<'a>(
        &'a mut self,
        state_id: &'a str,
        keys: &'a [String],
    ) -> StoreFuture<'a, std::result::Result<Vec<Option<Arc<str>>>, StoreError>> {
        crate::sim::record_read();
        self.read_shared_records(state_id, keys)
    }
}

fn content_hash(value: &str) -> String {
    nanocode_digest::blake3(value.as_bytes())
        .to_hex()
        .to_string()
}

fn record_key(value: &str) -> String {
    format!("{KEY_PREFIX}{}", content_hash(value))
}

fn key_matches(key: &str, content: &str) -> bool {
    match key.strip_prefix(KEY_PREFIX) {
        Some(hash) => content_hash(content) == hash,
        None => sha256_key(content) == key,
    }
}

fn sha256_key(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for b in nanocode_digest::Sha256::digest(value.as_bytes()) {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 15) as usize] as char);
    }
    out
}

fn string_literals(json: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let (bytes, mut at) = (json.as_bytes(), 0);
    std::iter::from_fn(move || {
        while at < bytes.len() && bytes[at] != b'"' {
            at += 1;
        }
        let start = at;
        at += 1;
        while at < bytes.len() {
            match bytes[at] {
                b'\\' => at += 2,
                b'"' => {
                    at += 1;
                    return Some(start..at);
                }
                _ => at += 1,
            }
        }
        None
    })
}

fn shared_literal(literal: &str) -> bool {
    (STEP_INLINE_BYTES..INLINE_BYTES).contains(&literal.len())
        && literal.starts_with('"')
        && literal.ends_with('"')
}

fn spliced_parts(record: &str) -> Result<(&str, &str)> {
    record
        .strip_prefix(SPLICED_PREFIX)
        .and_then(|r| r.split_once(SPLICE_END))
        .ok_or_else(|| inv("a spliced payload record has no splice list"))
}

fn splice_offsets(offsets: &str) -> impl Iterator<Item = Result<usize>> + '_ {
    offsets
        .split(SPLICE_SEPARATOR)
        .filter(|o| !o.is_empty())
        .map(|o| {
            o.parse::<usize>()
                .map_err(|e| inv(format!("a spliced payload offset {o}: {e}")))
        })
}

fn splice_placeholder(json: &str, off: usize) -> Result<&str> {
    let end = off + 1 + KEY_PREFIX.len() + HASH_HEX + 1;
    let ph = json
        .get(off..end)
        .ok_or_else(|| inv(format!("a spliced payload offset {off} is out of range")))?;
    ph.strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .filter(|k| k.starts_with(KEY_PREFIX) && EncodedPayload::is_key(k))
        .ok_or_else(|| {
            inv(format!(
                "a spliced payload offset {off} does not name a shared value"
            ))
        })
}

impl PartialEq for EncodedPayload {
    fn eq(&self, other: &Self) -> bool {
        match (&self.body, &other.body) {
            (Body::Content { json: a, keyed: ka }, Body::Content { json: b, keyed: kb })
                if ka.get().is_none() && kb.get().is_none() =>
            {
                a.json() == b.json()
            }
            _ => self.key() == other.key(),
        }
    }
}
impl Eq for EncodedPayload {}

fn serialize_within<S: Serializer>(
    payload: &EncodedPayload,
    limit: usize,
    s: S,
) -> std::result::Result<S::Ok, S::Error> {
    match payload.inline_within(limit) {
        Some(c) => s.collect_str(&format_args!("={c}")),
        None => s.serialize_str(payload.key()),
    }
}

fn deserialize_within<'de, D: Deserializer<'de>>(
    d: D,
    limit: usize,
) -> std::result::Result<EncodedPayload, D::Error> {
    let val = <Cow<'_, str> as Deserialize>::deserialize(d)?;
    let Some(c) = val.strip_prefix('=') else {
        return Ok(EncodedPayload::by_key(&val));
    };
    if c.len() >= limit {
        return Err(serde::de::Error::custom(
            "an inline payload exceeds its size limit",
        ));
    }
    Ok(EncodedPayload::from_json(c.into()))
}

pub(crate) mod step {
    use serde::{Deserializer, Serializer};

    use super::{EncodedPayload, STEP_INLINE_BYTES};

    pub fn serialize<S: Serializer>(p: &EncodedPayload, s: S) -> Result<S::Ok, S::Error> {
        super::serialize_within(p, STEP_INLINE_BYTES, s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<EncodedPayload, D::Error> {
        super::deserialize_within(d, STEP_INLINE_BYTES)
    }
}

pub(crate) mod head {
    use serde::{Deserialize, Deserializer, Serializer};

    use super::{EncodedPayload, INLINE_BYTES};

    #[allow(clippy::ref_option)]
    pub fn serialize<S: Serializer>(p: &Option<EncodedPayload>, s: S) -> Result<S::Ok, S::Error> {
        match p {
            Some(p) => super::serialize_within(p, INLINE_BYTES, s),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<EncodedPayload>, D::Error> {
        struct Within(EncodedPayload);
        impl<'de> Deserialize<'de> for Within {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                super::deserialize_within(d, INLINE_BYTES).map(Self)
            }
        }
        Ok(Option::<Within>::deserialize(d)?.map(|w| w.0))
    }
}
