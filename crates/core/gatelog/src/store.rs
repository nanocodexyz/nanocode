use std::borrow::Cow;
use std::collections::BTreeSet;
use std::future::ready;
use std::sync::Arc;

use nanocode_durability_core::{StoreError, StoreFuture};
use nanocode_platform::{MaybeSend, MaybeSync};
use nanocode_sync::Atom;

pub use crate::delta::PlainGate;
use crate::wire::{CHECK_BYTES, Encoded, Hash, Kind, session_key};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Session {
    id: String,
    key: u64,
}

impl Session {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        let id = id.into();
        let key = session_key(&id);
        Self { id, key }
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    #[must_use]
    pub const fn key(&self) -> u64 {
        self.key
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Head {
    pub epoch: u64,
    pub last: u64,
    pub root: u64,
    pub deferred_base: u64,
}

impl Head {
    #[must_use]
    pub const fn next(self) -> u64 {
        self.last + 1
    }

    #[must_use]
    pub const fn first(self) -> u64 {
        if self.root == 0 { 1 } else { self.root }
    }

    #[must_use]
    pub fn after(self, kind: Kind, seq: u64) -> Self {
        Self {
            epoch: self.epoch,
            last: seq,
            root: if kind == Kind::Compaction {
                seq
            } else {
                self.root
            },
            deferred_base: 0,
        }
    }

    #[must_use]
    pub fn deferring(self, compacted: u64) -> Self {
        if compacted > self.root
            && compacted <= self.last
            && self.deferred_base == 0
            && !crate::sim::mutated(crate::sim::Mutation::SqlLogDeferredBaseDropped)
        {
            Self {
                deferred_base: compacted,
                ..self
            }
        } else {
            self
        }
    }

    #[must_use]
    pub fn after_log(self, kind: Kind, seq: u64) -> Self {
        if kind == Kind::Compaction {
            Self {
                last: seq,
                deferred_base: seq,
                ..self
            }
        } else {
            Self {
                last: seq,
                root: if self.deferred_base > 0 {
                    self.deferred_base
                } else {
                    self.root
                },
                deferred_base: 0,
                ..self
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tip {
    pub head: Head,
    pub check: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opened {
    pub claimed: Head,
    pub stored: Result<Head, StoreError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenedLive {
    Absent,
    Snapshot(Tip),
    Live(Head, Option<u64>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateError {
    Fenced { head: Head },
    Uncertain,
    Backend(StoreError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    Committed(Head),
    Retry,
    Fenced(Head),
}

#[must_use]
pub fn check(record: &[u8]) -> Option<u64> {
    let at = record.len().checked_sub(CHECK_BYTES)?;
    Some(u64::from_le_bytes(record[at..].try_into().ok()?))
}

#[must_use]
pub fn resolve(sent: &Encoded, before: Head, tip: Tip) -> Resolution {
    let seq = sent.header.seq;
    if tip.head.epoch != before.epoch {
        return Resolution::Fenced(tip.head);
    }
    if tip.head.last == seq && tip.check.is_some() && tip.check == check(&sent.bytes) {
        let kind = sent.header.kind;
        return Resolution::Committed(if kind == Kind::Compaction && tip.head.root == seq {
            before.after(kind, seq)
        } else {
            before.after_log(kind, seq)
        });
    }
    if tip.head.last == before.last && before.next() == seq {
        Resolution::Retry
    } else {
        Resolution::Fenced(tip.head)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChunkKey {
    pub seq: u64,
    pub ord: u32,
    pub hash: Hash,
}

pub trait LiveSink: MaybeSend {
    fn head(&mut self, head: Head) -> Result<(), StoreError>;
    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError>;

    fn template(&mut self, _digest: Hash, _body: &[u8]) -> Result<(), StoreError> {
        Ok(())
    }

    fn wants_chunks(&self) -> bool {
        false
    }

    fn chunk(&mut self, _key: ChunkKey, _body: &[u8]) -> Result<(), StoreError> {
        Ok(())
    }

    fn chunk_owned(&mut self, key: ChunkKey, body: Vec<u8>) -> Result<(), StoreError> {
        self.chunk(key, &body)
    }

    fn gate_plain(&mut self, seq: u64, gate: &PlainGate) -> Result<(), StoreError> {
        self.gate(seq, &gate.record()?)
    }
}

pub trait ChunkSink: MaybeSend {
    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError>;

    fn chunk_owned(&mut self, key: ChunkKey, body: Vec<u8>) -> Result<(), StoreError> {
        self.chunk(key, &body)
    }
}

pub trait SnapshotSink: MaybeSend {
    fn row(&mut self, key: &[u8], body: &[u8]) -> Result<(), StoreError>;
    fn rows(&mut self, _rows: &Arc<nanocode_sync::Rows>, _prefix: &[u8]) {}

    fn lazy_rows(
        &mut self,
        _rows: &Arc<nanocode_sync::Rows>,
        _prefix: &[u8],
    ) -> Option<Vec<Vec<u8>>> {
        None
    }
}

#[derive(Debug)]
pub enum SnapshotBytes {
    Inline(Vec<u8>),
    Spilled(crate::spill::SpilledChunk),
}

impl SnapshotBytes {
    #[must_use]
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        if bytes.len() >= 64 * 1024
            && let Some(spilled) = crate::spill::spill_snapshot_chunk(&bytes)
        {
            return Self::Spilled(spilled);
        }
        Self::Inline(bytes)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Inline(bytes) => bytes.len(),
            Self::Spilled(spilled) => spilled.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn read(&self) -> Cow<'_, [u8]> {
        match self {
            Self::Inline(bytes) => Cow::Borrowed(bytes),
            Self::Spilled(spilled) => {
                Cow::Owned(spilled.read().expect("spilled snapshot row is readable"))
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SnapshotRows<'a> {
    pub head: &'a [u8],
    pub rows: &'a [(Vec<u8>, SnapshotBytes)],
    pub dropped: &'a [Vec<u8>],
    pub cleared: bool,
}

impl SnapshotRows<'_> {
    #[must_use]
    pub fn fits(&self, key: &[u8], per_byte: u64, limit: Option<u64>) -> bool {
        let Some(limit) = limit else {
            return true;
        };
        std::iter::once((0, self.head.len()))
            .chain(self.rows.iter().map(|(s, b)| (s.len(), b.len())))
            .all(|(suffix, body_len)| {
                per_byte * (key.len() + suffix + body_len) as u64 + 64 < limit
            })
    }
}

pub const RECORD_PREFIX: &[u8] = b"\0nanocode-session\0";
pub(crate) const RECORD_END: &[u8] = b"\0nanocode-session\x01";
pub const SNAPSHOT_PREFIX: &[u8] = b"\0nanocode-snapshot\0";
pub const CELLS_PREFIX: &[u8] = b"\0nanocode-cells\0";
pub const STORED_CELLS_SESSION_PREFIX: &str = "\0stored\0";
pub const JOURNAL_CELLS_SESSION_PREFIX: &str = "\0journal\0";

#[must_use]
pub fn cells_key(session: &Session) -> Vec<u8> {
    [CELLS_PREFIX, session.id().as_bytes()].concat()
}

#[must_use]
pub fn snapshot_key(session: &Session) -> Vec<u8> {
    [SNAPSHOT_PREFIX, session.id().as_bytes()].concat()
}

#[must_use]
pub fn snapshot_rows_range(session: &Session) -> (Vec<u8>, Vec<u8>) {
    let key = snapshot_key(session);
    let mut end = key.clone();
    end.push(1);
    (key, end)
}

#[must_use]
pub fn snapshot_chunks_range(session: &Session) -> (Vec<u8>, Vec<u8>) {
    let (mut start, end) = snapshot_rows_range(session);
    start.push(0);
    (start, end)
}

#[must_use]
pub fn record_key(session: &Session) -> Vec<u8> {
    [RECORD_PREFIX, session.id().as_bytes()].concat()
}

pub(crate) fn record_id(key: &[u8]) -> Result<String, StoreError> {
    key.strip_prefix(RECORD_PREFIX)
        .and_then(|id| std::str::from_utf8(id).ok())
        .map(str::to_owned)
        .ok_or_else(|| StoreError::Backend("a session record key names no session".to_owned()))
}

fn unkept() -> StoreError {
    StoreError::Backend("this gate store keeps no session records".to_owned())
}

struct TrackSnapshot<'a> {
    inner: &'a mut dyn SnapshotSink,
    saw_head: bool,
}

impl SnapshotSink for TrackSnapshot<'_> {
    fn row(&mut self, key: &[u8], body: &[u8]) -> Result<(), StoreError> {
        self.saw_head |= key.is_empty();
        self.inner.row(key, body)
    }

    fn rows(&mut self, source: &Arc<nanocode_sync::Rows>, prefix: &[u8]) {
        self.inner.rows(source, prefix);
    }

    fn lazy_rows(
        &mut self,
        source: &Arc<nanocode_sync::Rows>,
        prefix: &[u8],
    ) -> Option<Vec<Vec<u8>>> {
        self.inner.lazy_rows(source, prefix)
    }
}

struct RangeSink<'s> {
    after: u64,
    until: Option<u64>,
    sink: &'s mut dyn LiveSink,
    head: Option<Head>,
    past: bool,
}

const PAST_RANGE: &str = "the live read passed the end of its range";

impl LiveSink for RangeSink<'_> {
    fn head(&mut self, head: Head) -> Result<(), StoreError> {
        self.head = Some(head);
        self.sink.head(head)
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        if self.until.is_some_and(|u| seq > u) {
            self.past = true;
            return Err(StoreError::Backend(PAST_RANGE.to_owned()));
        }
        if seq > self.after {
            self.sink.gate(seq, record)?;
        }
        Ok(())
    }

    fn gate_plain(&mut self, seq: u64, gate: &PlainGate) -> Result<(), StoreError> {
        if self.until.is_some_and(|u| seq > u) {
            self.past = true;
            return Err(StoreError::Backend(PAST_RANGE.to_owned()));
        }
        if seq > self.after {
            self.sink.gate_plain(seq, gate)?;
        }
        Ok(())
    }

    fn template(&mut self, digest: Hash, body: &[u8]) -> Result<(), StoreError> {
        self.sink.template(digest, body)
    }

    fn wants_chunks(&self) -> bool {
        self.sink.wants_chunks()
    }

    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        if key.seq > self.after && self.until.is_none_or(|u| key.seq <= u) {
            self.sink.chunk(key, body)?;
        }
        Ok(())
    }

    fn chunk_owned(&mut self, key: ChunkKey, body: Vec<u8>) -> Result<(), StoreError> {
        if key.seq > self.after && self.until.is_none_or(|u| key.seq <= u) {
            self.sink.chunk_owned(key, body)?;
        }
        Ok(())
    }
}

pub trait GateStore: MaybeSend + MaybeSync {
    fn forget<'a>(&'a self, _s: &'a Session) -> StoreFuture<'a, Result<bool, StoreError>> {
        Box::pin(ready(Err(StoreError::Backend(
            "this gate store cannot delete sessions".to_owned(),
        ))))
    }

    fn keeps_records(&self) -> bool {
        false
    }

    fn put_record<'a>(
        &'a self,
        _s: &'a Session,
        _b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(ready(Err(unkept())))
    }

    fn put_record_fenced<'a>(
        &'a self,
        session: &'a Session,
        _epoch: u64,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.put_record(session, body)
    }

    fn records(&self) -> StoreFuture<'_, Result<Vec<(String, Vec<u8>)>, StoreError>> {
        Box::pin(ready(Err(unkept())))
    }

    fn keeps_snapshots(&self) -> bool {
        false
    }

    fn last_stored_bytes(&self, _session: &Session) -> Option<u64> {
        None
    }

    fn reads_snapshots(&self) -> bool {
        self.keeps_snapshots()
    }

    fn next_epoch(&self, _current: u64) -> Option<u64> {
        None
    }

    fn claim_and_append<'a>(
        &'a self,
        session: &'a Session,
        expected: Head,
        gate: &'a Encoded,
        templates: &'a [Hash],
        uploads: &'a [(Hash, &'a [u8])],
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            let claimed = self.claim(session).await.map_err(GateError::Backend)?;
            if claimed.last != expected.last || claimed.root != expected.root {
                return Err(GateError::Fenced { head: claimed });
            }
            let head = Head {
                deferred_base: expected.deferred_base,
                ..claimed
            };
            self.append_templated(session, head, gate, templates, uploads)
                .await
        })
    }

    fn open_live<'a>(
        &'a self,
        session: &'a Session,
        snapshot: &'a mut dyn SnapshotSink,
        live: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<OpenedLive, StoreError>> {
        Box::pin(async move {
            if self.reads_snapshots() {
                let mut track = TrackSnapshot {
                    inner: snapshot,
                    saw_head: false,
                };
                let tip = self.snapshot_rows_and_tip(session, &mut track).await?;
                if track.saw_head
                    && let Some(tip) = tip
                {
                    return Ok(OpenedLive::Snapshot(tip));
                }
                let Some(tip) = tip else {
                    return Ok(OpenedLive::Absent);
                };
                if tip.head.last == 0 {
                    return Ok(OpenedLive::Live(tip.head, tip.check));
                }
                return Ok(OpenedLive::Live(self.live(session, live).await?, tip.check));
            }
            match self.live(session, live).await {
                Ok(head) => Ok(OpenedLive::Live(head, None)),
                Err(error) => match self.tip(session).await {
                    Ok(None) => Ok(OpenedLive::Absent),
                    _ => Err(error),
                },
            }
        })
    }

    fn put_snapshot<'a>(
        &'a self,
        _s: &'a Session,
        _b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(ready(Ok(())))
    }

    fn snapshot<'a>(
        &'a self,
        _s: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(ready(Ok(None)))
    }

    fn put_snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        write: SnapshotRows<'a>,
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            if !write.rows.is_empty() || write.cleared || !write.dropped.is_empty() {
                return Ok(false);
            }
            self.put_snapshot(session, write.head).await.map(|()| true)
        })
    }

    fn snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if let Some(head) = self.snapshot(session).await? {
                sink.row(&[], &head)?;
            }
            Ok(())
        })
    }

    fn snapshot_rows_and_tip<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        Box::pin(async move {
            self.snapshot_rows(session, sink).await?;
            self.tip(session).await
        })
    }

    fn keeps_cells(&self) -> bool {
        false
    }

    fn put_cells<'a>(
        &'a self,
        _s: &'a Session,
        _b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(ready(Err(StoreError::Backend(
            "this gate store keeps no Code Mode cell journals".to_owned(),
        ))))
    }

    fn put_cells_many<'a>(
        &'a self,
        entries: &'a [(&'a Session, &'a [u8])],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            for (session, body) in entries {
                self.put_cells(session, body).await?;
            }
            Ok(())
        })
    }

    fn cells<'a>(
        &'a self,
        _s: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(ready(Ok(None)))
    }

    fn cells_many<'a>(
        &'a self,
        sessions: &'a [Session],
    ) -> StoreFuture<'a, Result<Vec<Option<Vec<u8>>>, StoreError>> {
        Box::pin(async move {
            let mut bodies = Vec::with_capacity(sessions.len());
            for session in sessions {
                bodies.push(self.cells(session).await?);
            }
            Ok(bodies)
        })
    }

    fn claim<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>>;
    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>>;

    fn open<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Opened, StoreError>> {
        Box::pin(async move {
            let claimed = self.claim(session).await?;
            let stored = self.live(session, sink).await;
            Ok(Opened { claimed, stored })
        })
    }

    fn append<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>>;

    fn append_templated<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
        _templates: &'a [Hash],
        uploads: &'a [(Hash, &'a [u8])],
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            for (digest, body) in uploads {
                if self
                    .template(digest)
                    .await
                    .map_err(GateError::Backend)?
                    .is_none()
                {
                    self.put_template(digest, body)
                        .await
                        .map_err(GateError::Backend)?;
                }
            }
            self.append(session, head, gate).await
        })
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>>;

    fn live_after<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            if after == 0 {
                return self.live(session, sink).await;
            }
            let mut filtered = RangeSink {
                after,
                until: None,
                sink,
                head: None,
                past: false,
            };
            self.live(session, &mut filtered).await
        })
    }

    fn live_range<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        until: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            let mut range = RangeSink {
                after: 0,
                until: Some(until),
                sink,
                head: None,
                past: false,
            };
            let read = self.live_after(session, after, &mut range).await;
            match (read, range.head) {
                (Err(_), Some(head)) if range.past => Ok(head),
                (read, _) => read,
            }
        })
    }

    fn gates_after<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        limit: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.live_range(session, after, after.saturating_add(limit), sink)
    }

    fn session_tips(&self) -> StoreFuture<'_, Result<Option<Vec<(String, u64)>>, StoreError>> {
        Box::pin(ready(Ok(None)))
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>>;

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>>;

    fn put_template<'a>(
        &'a self,
        digest: &'a Hash,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>>;
}

pub struct NotifyingGates<S> {
    inner: S,
    dirty: Atom<BTreeSet<String>>,
}

impl<S> NotifyingGates<S> {
    #[must_use]
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            dirty: Atom::new(BTreeSet::new()),
        }
    }

    #[must_use]
    pub fn inner(&self) -> &S {
        &self.inner
    }

    pub fn mark_dirty(&self, session_id: &str) {
        self.dirty.update(|set| {
            set.insert(session_id.to_owned());
        });
    }

    #[must_use]
    pub fn has_dirty(&self) -> bool {
        !self.dirty.get().is_empty()
    }

    #[must_use]
    pub fn take_dirty(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.dirty.update(|set| out.extend(std::mem::take(set)));
        out
    }
}

impl<S: GateStore> GateStore for NotifyingGates<S> {
    fn forget<'a>(&'a self, s: &'a Session) -> StoreFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let deleted = self.inner.forget(s).await?;
            self.dirty.update(|d| {
                d.remove(s.id());
            });
            Ok(deleted)
        })
    }

    fn keeps_records(&self) -> bool {
        self.inner.keeps_records()
    }

    fn put_record<'a>(
        &'a self,
        s: &'a Session,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_record(s, b)
    }

    fn records(&self) -> StoreFuture<'_, Result<Vec<(String, Vec<u8>)>, StoreError>> {
        self.inner.records()
    }

    fn keeps_snapshots(&self) -> bool {
        self.inner.keeps_snapshots()
    }

    fn reads_snapshots(&self) -> bool {
        self.inner.reads_snapshots()
    }

    fn put_snapshot<'a>(
        &'a self,
        s: &'a Session,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_snapshot(s, b)
    }

    fn snapshot<'a>(
        &'a self,
        s: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.inner.snapshot(s)
    }

    fn put_snapshot_rows<'a>(
        &'a self,
        s: &'a Session,
        w: SnapshotRows<'a>,
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        self.inner.put_snapshot_rows(s, w)
    }

    fn snapshot_rows<'a>(
        &'a self,
        s: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.snapshot_rows(s, sink)
    }

    fn snapshot_rows_and_tip<'a>(
        &'a self,
        s: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        self.inner.snapshot_rows_and_tip(s, sink)
    }

    fn keeps_cells(&self) -> bool {
        self.inner.keeps_cells()
    }

    fn put_cells<'a>(
        &'a self,
        s: &'a Session,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_cells(s, b)
    }

    fn put_cells_many<'a>(
        &'a self,
        e: &'a [(&'a Session, &'a [u8])],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_cells_many(e)
    }

    fn cells<'a>(&'a self, s: &'a Session) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.inner.cells(s)
    }

    fn cells_many<'a>(
        &'a self,
        s: &'a [Session],
    ) -> StoreFuture<'a, Result<Vec<Option<Vec<u8>>>, StoreError>> {
        self.inner.cells_many(s)
    }

    fn claim<'a>(&'a self, s: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.claim(s)
    }

    fn tip<'a>(&'a self, s: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        self.inner.tip(s)
    }

    fn open<'a>(
        &'a self,
        s: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Opened, StoreError>> {
        self.inner.open(s, sink)
    }

    fn append<'a>(
        &'a self,
        s: &'a Session,
        h: Head,
        g: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            let next = self.inner.append(s, h, g).await?;
            self.mark_dirty(s.id());
            Ok(next)
        })
    }

    fn append_templated<'a>(
        &'a self,
        s: &'a Session,
        h: Head,
        g: &'a Encoded,
        t: &'a [Hash],
        u: &'a [(Hash, &'a [u8])],
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            let next = self.inner.append_templated(s, h, g, t, u).await?;
            self.mark_dirty(s.id());
            Ok(next)
        })
    }

    fn live<'a>(
        &'a self,
        s: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.live(s, sink)
    }

    fn live_after<'a>(
        &'a self,
        s: &'a Session,
        a: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.live_after(s, a, sink)
    }

    fn live_range<'a>(
        &'a self,
        s: &'a Session,
        a: u64,
        u: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.live_range(s, a, u, sink)
    }

    fn gates_after<'a>(
        &'a self,
        s: &'a Session,
        a: u64,
        l: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.gates_after(s, a, l, sink)
    }

    fn session_tips(&self) -> StoreFuture<'_, Result<Option<Vec<(String, u64)>>, StoreError>> {
        self.inner.session_tips()
    }

    fn chunks<'a>(
        &'a self,
        s: &'a Session,
        k: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.chunks(s, k, sink)
    }

    fn template<'a>(&'a self, d: &'a Hash) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.inner.template(d)
    }

    fn put_template<'a>(
        &'a self,
        d: &'a Hash,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_template(d, b)
    }
}
