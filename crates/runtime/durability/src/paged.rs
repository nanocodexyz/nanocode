use std::collections::HashSet;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    DurableSession, EncodedPayload, Error, Result, StoreRecord, session::DurableOwner,
    shared_store::SharedStore,
};

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidState(msg.into())
}

#[derive(Clone, Copy)]
enum Source<'a> {
    Owner(&'a DurableOwner),
    Session(&'a DurableSession),
    Store(&'a SharedStore, &'a str),
}

#[derive(Clone, Copy)]
pub struct PayloadReader<'a>(Source<'a>);

impl<'a> From<&'a DurableOwner> for PayloadReader<'a> {
    fn from(value: &'a DurableOwner) -> Self {
        Self(Source::Owner(value))
    }
}

impl<'a> From<&'a DurableSession> for PayloadReader<'a> {
    fn from(value: &'a DurableSession) -> Self {
        Self(Source::Session(value))
    }
}

async fn load_store(
    store: &SharedStore,
    id: &str,
    payloads: &[EncodedPayload],
    take: bool,
) -> Result<Vec<EncodedPayload>> {
    match store.payload_memo.as_deref() {
        Some(memo) if take => memo.take_many(payloads, store, id).await,
        Some(memo) => memo.load_many(payloads, store, id).await,
        None => EncodedPayload::load_many(payloads, &mut store.clone(), id).await,
    }
}

impl<'a> PayloadReader<'a> {
    pub(crate) const fn store(store: &'a SharedStore, state_id: &'a str) -> Self {
        Self(Source::Store(store, state_id))
    }

    pub async fn load_payloads(self, payloads: Vec<EncodedPayload>) -> Result<Vec<EncodedPayload>> {
        match self.0 {
            Source::Owner(owner) => owner.load_payloads(payloads).await,
            Source::Session(session) => session.resolve_many(payloads).await,
            Source::Store(store, id) => load_store(store, id, &payloads, false).await,
        }
    }

    pub async fn take_payloads(self, payloads: Vec<EncodedPayload>) -> Result<Vec<EncodedPayload>> {
        match self.0 {
            Source::Store(store, id) => load_store(store, id, &payloads, true).await,
            Source::Owner(_) | Source::Session(_) => self.load_payloads(payloads).await,
        }
    }

    pub async fn load_payload(self, payload: EncodedPayload) -> Result<EncodedPayload> {
        match self.0 {
            Source::Owner(owner) => owner.load_payload(payload).await,
            Source::Session(session) => session.resolve(&payload).await,
            Source::Store(store, id) => match store.payload_memo.as_deref() {
                Some(m) => m
                    .load_many(std::slice::from_ref(&payload), store, id)
                    .await?
                    .pop()
                    .ok_or_else(|| invalid("payload load lost a payload")),
                None => payload.load(&mut store.clone(), id).await,
            },
        }
    }
}

const GROUP: usize = 16;

#[derive(Clone, Default, Deserialize, PartialEq, Serialize)]
pub struct Sequence {
    tail: Option<Tail>,
}

impl Sequence {
    #[must_use]
    pub fn count(&self) -> Option<usize> {
        match &self.tail {
            None => Some(0),
            Some(Tail::Chained(_)) => None,
            Some(Tail::Sealed(s)) => Some(s.counts()[0]),
        }
    }
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
enum Tail {
    Sealed(Sealed),
    Chained(EncodedPayload),
}

#[derive(Clone, Default, Deserialize, PartialEq, Serialize)]
struct Sealed {
    levels: Vec<Vec<EncodedPayload>>,
    items: Vec<EncodedPayload>,
}

impl Sealed {
    fn counts(&self) -> Vec<usize> {
        let mut counts: Vec<_> = std::iter::once(&self.items)
            .chain(&self.levels)
            .map(Vec::len)
            .collect();
        let mut above = 0;
        for c in counts.iter_mut().rev() {
            above = above * GROUP + *c;
            *c = above;
        }
        counts
    }
}

#[derive(Deserialize)]
struct Page {
    previous: Option<EncodedPayload>,
    items: Vec<EncodedPayload>,
}

#[derive(Deserialize, Serialize)]
struct Group {
    entries: Vec<EncodedPayload>,
}

#[derive(Serialize)]
struct GroupRef<'a> {
    entries: &'a [EncodedPayload],
}

pub struct Prepared {
    pub payload: EncodedPayload,
    pub keys: HashSet<String>,
}

#[derive(Clone, Default)]
pub struct SequenceLog {
    levels: Vec<Vec<EncodedPayload>>,
    released: Vec<usize>,
    skipped: Vec<usize>,
}

impl SequenceLog {
    #[must_use]
    pub fn resume(sequence: &Sequence) -> Option<Self> {
        let sealed = match &sequence.tail {
            None => return Some(Self::default()),
            Some(Tail::Chained(_)) => return None,
            Some(Tail::Sealed(s)) => s,
        };
        let levels: Vec<Vec<_>> = std::iter::once(&sealed.items)
            .chain(&sealed.levels)
            .map(|e| e.iter().map(EncodedPayload::reference).collect())
            .collect();
        let skipped = sealed
            .counts()
            .into_iter()
            .zip(&levels)
            .map(|(c, e)| c - e.len())
            .collect();
        Some(Self {
            released: levels.iter().map(Vec::len).collect(),
            levels,
            skipped,
        })
    }

    #[must_use]
    pub fn forget_sealed(&self) -> Option<Self> {
        Self::resume(&self.sequence())
    }

    #[must_use]
    pub fn floor(&self) -> usize {
        self.skipped(0)
    }

    #[must_use]
    pub fn held(&self) -> usize {
        self.levels.iter().map(Vec::len).sum()
    }

    fn skipped(&self, level: usize) -> usize {
        self.skipped.get(level).copied().unwrap_or(0)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.skipped(0) + self.levels.first().map_or(0, Vec::len)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn items(&self) -> &[EncodedPayload] {
        self.levels.first().map_or(&[], Vec::as_slice)
    }

    pub fn truncate(&mut self, len: usize) {
        assert!(
            len >= self.skipped(0),
            "a resumed sequence log truncated into the prefix it no longer holds"
        );
        let mut count = len;
        for (lvl, entries) in self.levels.iter_mut().enumerate() {
            entries.truncate(count - self.skipped.get(lvl).copied().unwrap_or(0));
            count /= GROUP;
        }
        while self.levels.len() > self.skipped.len()
            && self.levels.last().is_some_and(Vec::is_empty)
        {
            self.levels.pop();
        }
        self.released.truncate(self.levels.len());
        for (released, lvl) in self.released.iter_mut().zip(&self.levels) {
            *released = (*released).min(lvl.len());
        }
    }

    pub fn push(&mut self, item: EncodedPayload) -> Result<()> {
        self.push_known(item, None)
    }

    pub fn push_known(
        &mut self,
        item: EncodedPayload,
        known: Option<&HashSet<String>>,
    ) -> Result<()> {
        let mut entry = item;
        for level in 0.. {
            if self.levels.len() == level {
                self.levels.push(Vec::new());
                self.released.push(0);
            }
            let skipped = self.skipped(level);
            let entries = &mut self.levels[level];
            entries.push(entry);
            if !(skipped + entries.len()).is_multiple_of(GROUP) {
                return Ok(());
            }
            let group = &entries[entries.len() - GROUP..];
            let encoded = EncodedPayload::encode(&GroupRef { entries: group })?;
            entry = if known.is_some_and(|k| k.contains(encoded.key())) {
                encoded.reference()
            } else {
                encoded.with_payloads(group.to_vec())
            };
        }
        Ok(())
    }

    pub fn sync(
        &mut self,
        unchanged: usize,
        items: impl IntoIterator<Item = Result<EncodedPayload>>,
    ) -> Result<()> {
        self.sync_known(unchanged, items, None)
    }

    pub fn sync_known(
        &mut self,
        unchanged: usize,
        items: impl IntoIterator<Item = Result<EncodedPayload>>,
        known: Option<&HashSet<String>>,
    ) -> Result<()> {
        self.truncate(unchanged);
        for item in items {
            self.push_known(item?, known)?;
        }
        Ok(())
    }

    fn unsealed(&self, level: usize) -> &[EncodedPayload] {
        let skipped = self.skipped(level);
        let entries = &self.levels[level];
        &entries[(skipped + entries.len()) / GROUP * GROUP - skipped..]
    }

    #[must_use]
    pub fn sequence(&self) -> Sequence {
        if self.levels.is_empty() {
            return Sequence::default();
        }
        let refs = |lvl| {
            self.unsealed(lvl)
                .iter()
                .map(EncodedPayload::reference)
                .collect()
        };
        Sequence {
            tail: Some(Tail::Sealed(Sealed {
                levels: (1..self.levels.len()).map(refs).collect(),
                items: refs(0),
            })),
        }
    }

    pub fn frontier(&self) -> impl Iterator<Item = &EncodedPayload> {
        (0..self.levels.len()).flat_map(move |lvl| self.unsealed(lvl))
    }

    pub fn release(&mut self) {
        for (released, entries) in self.released.iter_mut().zip(&mut self.levels) {
            for entry in &mut entries[*released..] {
                *entry = entry.reference();
            }
            *released = entries.len();
        }
    }
}

pub struct PagedWriter<'a> {
    known: &'a HashSet<String>,
    keys: HashSet<String>,
    records: Vec<StoreRecord>,
}

impl<'a> PagedWriter<'a> {
    #[must_use]
    pub fn new(known: &'a HashSet<String>) -> Self {
        Self {
            known,
            keys: HashSet::new(),
            records: Vec::new(),
        }
    }

    fn keep(&mut self, payload: &EncodedPayload) {
        let key = payload.key();
        if self.keys.insert(key.to_owned()) && !self.known.contains(key) {
            payload.clone().stage(&mut self.records);
        }
    }

    pub fn sequence<T: Serialize>(&mut self, items: &[T]) -> Result<Sequence> {
        self.sequence_iter(items)
    }

    pub fn sequence_iter<'i, T: Serialize + 'i>(
        &mut self,
        items: impl IntoIterator<Item = &'i T>,
    ) -> Result<Sequence> {
        let mut log = SequenceLog::default();
        for item in items {
            let payload = EncodedPayload::encode(item)?;
            self.keep(&payload);
            log.push(payload.reference())?;
        }
        for page in log.levels.iter().skip(1).flatten() {
            self.keep(page);
        }
        Ok(log.sequence())
    }

    pub fn finish<T: Serialize>(self, value: &T) -> Result<Prepared> {
        Ok(Prepared {
            payload: EncodedPayload::encode(value)?.with_records(self.records),
            keys: self.keys,
        })
    }
}

fn note_keys(keys: &mut HashSet<String>, refs: &[EncodedPayload]) {
    keys.extend(refs.iter().map(|r| r.key().to_owned()));
}

async fn load_refs(
    reader: PayloadReader<'_>,
    refs: Vec<EncodedPayload>,
) -> Result<Vec<EncodedPayload>> {
    if refs.is_empty() {
        Ok(Vec::new())
    } else {
        reader.load_payloads(refs).await
    }
}

async fn decode_refs<T: DeserializeOwned>(
    reader: PayloadReader<'_>,
    refs: Vec<EncodedPayload>,
) -> Result<Vec<T>> {
    load_refs(reader, refs)
        .await?
        .into_iter()
        .map(|p| p.decode())
        .collect()
}

pub async fn load_sequence<T: DeserializeOwned>(
    reader: PayloadReader<'_>,
    sequence: Sequence,
    keys: &mut HashSet<String>,
) -> Result<Vec<T>> {
    decode_refs(reader, sequence_references(reader, sequence, keys).await?).await
}

pub async fn load_sequence_payloads(
    reader: PayloadReader<'_>,
    sequence: Sequence,
    keys: &mut HashSet<String>,
) -> Result<Vec<EncodedPayload>> {
    load_refs(reader, sequence_references(reader, sequence, keys).await?).await
}

pub async fn sequence_references(
    reader: PayloadReader<'_>,
    sequence: Sequence,
    keys: &mut HashSet<String>,
) -> Result<Vec<EncodedPayload>> {
    let refs = match sequence.tail {
        None => return Ok(Vec::new()),
        Some(Tail::Chained(tail)) => chained(reader, tail, keys).await?,
        Some(Tail::Sealed(sealed)) => unsealed(reader, sealed, keys).await?,
    };
    note_keys(keys, &refs);
    Ok(refs)
}

pub async fn load_sequence_from<T: DeserializeOwned>(
    reader: PayloadReader<'_>,
    sequence: Sequence,
    from: usize,
    keys: &mut HashSet<String>,
) -> Result<Vec<T>> {
    decode_refs(
        reader,
        sequence_references_from(reader, sequence, from, keys).await?,
    )
    .await
}

pub async fn sequence_references_from(
    reader: PayloadReader<'_>,
    sequence: Sequence,
    from: usize,
    keys: &mut HashSet<String>,
) -> Result<Vec<EncodedPayload>> {
    let refs = match sequence.tail {
        Some(Tail::Sealed(sealed)) if from > 0 => suffix(reader, sealed, from, keys).await?,
        tail => {
            let mut refs = sequence_references(reader, Sequence { tail }, keys).await?;
            if from > refs.len() {
                return Err(invalid(format!(
                    "a sequence of {} entries cannot skip its first {from}",
                    refs.len()
                )));
            }
            refs.drain(..from);
            return Ok(refs);
        }
    };
    note_keys(keys, &refs);
    Ok(refs)
}

async fn suffix(
    reader: PayloadReader<'_>,
    sealed: Sealed,
    from: usize,
    keys: &mut HashSet<String>,
) -> Result<Vec<EncodedPayload>> {
    let total = sealed.counts()[0];
    if from > total {
        return Err(invalid(format!(
            "a sequence of {total} entries cannot skip its first {from}"
        )));
    }
    let mut pending: Vec<_> = sealed.items.into_iter().rev().map(|i| (i, 1)).collect();
    for (lvl, groups) in sealed.levels.into_iter().enumerate() {
        let span = GROUP.pow(u32::try_from(lvl + 1).expect("a sequence has few levels"));
        pending.extend(groups.into_iter().rev().map(|g| (g, span)));
    }
    let mut offset = 0;
    let mut refs = Vec::with_capacity(total - from);
    while let Some((entry, span)) = pending.pop() {
        if offset + span <= from {
            offset += span;
            continue;
        }
        if span == 1 {
            refs.push(entry);
            offset += 1;
            continue;
        }
        keys.insert(entry.key().to_owned());
        let group = reader.load_payload(entry).await?.decode::<Group>()?;
        if group.entries.len() != GROUP {
            return Err(invalid(format!(
                "a sealed sequence group holds {} entries, not {GROUP}",
                group.entries.len()
            )));
        }
        let child = span / GROUP;
        pending.extend(group.entries.into_iter().rev().map(|e| (e, child)));
    }
    if refs.len() != total - from {
        return Err(invalid(format!(
            "a sequence of {total} entries held {} after skipping its first {from}",
            refs.len() + from
        )));
    }
    Ok(refs)
}

async fn unsealed(
    reader: PayloadReader<'_>,
    sealed: Sealed,
    keys: &mut HashSet<String>,
) -> Result<Vec<EncodedPayload>> {
    let mut levels = sealed.levels;
    let mut pending = levels.pop().unwrap_or_default();
    loop {
        note_keys(keys, &pending);
        let mut entries = Vec::new();
        for page in reader.load_payloads(std::mem::take(&mut pending)).await? {
            entries.extend(page.decode::<Group>()?.entries);
        }
        match levels.pop() {
            Some(inline) => {
                entries.extend(inline);
                pending = entries;
            }
            None => {
                entries.extend(sealed.items);
                return Ok(entries);
            }
        }
    }
}

async fn chained(
    reader: PayloadReader<'_>,
    tail: EncodedPayload,
    keys: &mut HashSet<String>,
) -> Result<Vec<EncodedPayload>> {
    let mut pages = Vec::new();
    let mut next = Some(tail);
    while let Some(r) = next {
        keys.insert(r.key().to_owned());
        let page: Page = reader.load_payload(r).await?.decode()?;
        next = page.previous;
        pages.push(page.items);
    }
    Ok(pages.into_iter().rev().flatten().collect())
}
