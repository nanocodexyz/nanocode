use std::{
    fmt,
    ops::Range,
    sync::{
        Arc, LazyLock, OnceLock, Weak,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
};

use nanocode_digest::{Blake3, Hash, Xxh64};
use nanocode_sync::{Atom, ExternalBlob, SectionBytes, SharedStr, Slot};
use nanocode_zstd::{DecoderOptions, StreamingDecoder};
use serde::Serialize;
use serde_json::{Value, value::RawValue};

use crate::{
    ClaudeError, ClaudeToolSpec, MessageDigests, MessageLayout, RecordSource, WireMessage,
};

const SPILL_WIRE_CHUNKS: bool = cfg!(not(target_family = "wasm"));
const NO_WIRE_ID: usize = usize::MAX;
const SEED_TAG: u8 = 1;
const CHAIN_MARK_EVERY: usize = 256;
const CHUNK_TARGET: usize = 128 * 1024;
const WIRE_BODY_VERSION: u8 = 1;
const WIRE_BODY_HEAD: usize = 32;
const WIRE_BODY_CHUNK: usize = 24;
const WIRE_BODY_FRAME_LEVEL: i32 = 1;
static NEXT_SEALED_ID: AtomicU64 = AtomicU64::new(1);

#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct WireStamp {
    pub list: u64,
    pub edits: u64,
    pub prev_edits: u64,
    pub edit_floor: usize,
}
impl PartialEq for WireStamp {
    fn eq(&self, o: &Self) -> bool {
        self.list == o.list && self.edits == o.edits
    }
}
impl Eq for WireStamp {}
impl WireStamp {
    #[must_use]
    pub const fn new(list: u64, edits: u64) -> Self {
        Self {
            list,
            edits,
            prev_edits: edits,
            edit_floor: usize::MAX,
        }
    }
    #[must_use]
    pub const fn shares(&self, earlier: Self) -> Option<usize> {
        if self.list != earlier.list {
            return None;
        }
        if self.edits == earlier.edits {
            return Some(usize::MAX);
        }
        let ok = self.edit_floor < usize::MAX
            && earlier.edits >= self.prev_edits
            && earlier.edits < self.edits;
        if ok { Some(self.edit_floor) } else { None }
    }
}

pub(crate) struct Encoded<T> {
    value: T,
    pub(crate) raw: Box<RawValue>,
    pub(crate) digest: Hash,
    pub(crate) fingerprint: String,
}
type Entries<T> = Atom<Vec<Weak<Encoded<T>>>>;

fn pack_id(id: Option<u64>) -> usize {
    id.and_then(|v| usize::try_from(v).ok())
        .filter(|&v| v != NO_WIRE_ID)
        .unwrap_or(NO_WIRE_ID)
}
fn known_prefix<M: WireMessage>(
    mine: Option<WireStamp>,
    len: usize,
    ids: &[usize],
    msgs: &[M],
    theirs: Option<WireStamp>,
) -> usize {
    if let (Some(m), Some(t)) = (mine, theirs)
        && let Some(upto) = t.shares(m)
    {
        return len.min(upto).min(msgs.len());
    }
    if ids.is_empty() {
        return 0;
    }
    ids.iter()
        .zip(msgs)
        .take_while(|(k, m)| **k != NO_WIRE_ID && Some(**k as u64) == m.wire_id())
        .count()
}
fn fingerprint(checks: &[u64]) -> u64 {
    let mut h = Xxh64::default();
    for c in checks {
        h.update(&c.to_le_bytes());
    }
    h.finish()
}
fn le_u32(b: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?)).ok()
}
fn le_u64(b: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?)).ok()
}
fn wire_end(end: usize) -> u32 {
    u32::try_from(end).expect("sealed chunk fits u32")
}
fn next_sealed_id() -> u64 {
    NEXT_SEALED_ID.fetch_add(1, Ordering::Relaxed)
}
fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u32(out: &mut Vec<u8>, v: usize) -> Option<()> {
    out.extend_from_slice(&u32::try_from(v).ok()?.to_le_bytes());
    Some(())
}
fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_u64(out, b.len() as u64);
    out.extend_from_slice(b);
}
fn shrink_cap<T>(v: &mut Vec<T>) {
    if v.capacity() > 4 * CHAIN_MARK_EVERY {
        v.shrink_to(2 * CHAIN_MARK_EVERY);
    }
}

#[derive(Clone)]
struct Mark(usize, Box<[u8]>, Box<[u8]>, Option<Xxh64>, bool);
impl Mark {
    fn new(at: usize, r: &Blake3, s: &Blake3, c: Option<Xxh64>, marked: bool) -> Self {
        Self(
            at,
            r.state().into_boxed_slice(),
            s.state().into_boxed_slice(),
            c,
            marked,
        )
    }
    fn chain(&self) -> (usize, Blake3, Blake3, Option<Xxh64>) {
        (
            self.0,
            Blake3::from_state(&self.1).expect("read hasher"),
            Blake3::from_state(&self.2).expect("sent hasher"),
            self.3.clone(),
        )
    }
}

struct SeedReader<'a>(&'a [u8]);
impl<'a> SeedReader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }
    fn word(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn usize(&mut self) -> Option<usize> {
        usize::try_from(self.word()?).ok()
    }
    fn hasher(&mut self) -> Option<Blake3> {
        let n = self.usize()?;
        Blake3::from_state(self.take(n)?)
    }
}
fn parse_seed_head(seed: &[u8]) -> Option<(usize, u64)> {
    let mut r = SeedReader(seed);
    (r.take(1)? == [SEED_TAG])
        .then(|| Some((r.usize()?, r.word()?)))
        .flatten()
}

#[derive(Default)]
pub(crate) struct Hashed {
    hashes_from: usize,
    digests: Vec<MessageDigests>,
    checks_from: usize,
    checks: Vec<u64>,
    checks_hash: Option<Xxh64>,
    planted_chunks: Option<(usize, Vec<Arc<ExternalChunk>>)>,
    ids: Vec<usize>,
    len: usize,
    stamp: Option<WireStamp>,
    pub(crate) read: Blake3,
    pub(crate) sent: Blake3,
    marks: Vec<Mark>,
}
impl Hashed {
    pub(crate) const fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub(crate) fn known_stamped<M: WireMessage>(&self, msgs: &[M], s: Option<WireStamp>) -> usize {
        known_prefix(self.stamp, self.len, &self.ids, msgs, s)
    }
    pub(crate) fn shared(&self, known: usize, fresh: &[MessageDigests]) -> usize {
        if known < self.hashes_from {
            return known;
        }
        let tail = &self.digests[known - self.hashes_from..];
        known
            + tail
                .iter()
                .zip(fresh)
                .take_while(|(k, m)| k.sent == m.sent)
                .count()
    }
    pub(crate) fn missing(&self, shared: usize, known: usize) -> Range<usize> {
        let start = if self.len <= shared {
            self.len
        } else {
            self.marks
                .iter()
                .rev()
                .find(|m| m.0 <= shared)
                .map_or(0, |m| m.0)
        };
        let end = self.hashes_from.min(known);
        start.min(end)..end
    }
    pub(crate) fn resume(
        self,
        shared: usize,
        known: usize,
        ids: impl Iterator<Item = Option<u64>>,
        filled: Vec<MessageDigests>,
        fresh: Vec<MessageDigests>,
        stamp: Option<WireStamp>,
    ) -> Self {
        let missing = self.missing(shared, known);
        assert_eq!(filled.len(), missing.len());
        let (at, mut read, mut sent, mut cs) = if self.len <= shared {
            (
                self.len,
                self.read.clone(),
                self.sent.clone(),
                self.checks_hash.clone(),
            )
        } else {
            self.marks
                .iter()
                .rev()
                .find(|m| m.0 <= shared)
                .map(Mark::chain)
                .unwrap_or_else(|| {
                    (
                        0,
                        Blake3::default(),
                        Blake3::default(),
                        Some(Xxh64::default()),
                    )
                })
        };
        let Self {
            mut hashes_from,
            mut digests,
            mut checks_from,
            mut checks,
            mut planted_chunks,
            ids: mut kept,
            marks,
            ..
        } = self;
        if hashes_from >= known {
            digests.clear();
            hashes_from = known;
        } else {
            digests.truncate(known - hashes_from);
        }
        if !missing.is_empty() {
            assert_eq!(missing.end, hashes_from);
            for (off, d) in filled.iter().enumerate() {
                let idx = missing.start + off;
                if idx >= checks_from {
                    assert_eq!(checks.get(idx - checks_from), Some(&d.check));
                }
            }
            let fill_checks: Vec<u64> = filled.iter().map(|d| d.check).collect();
            let mut prefix = filled;
            prefix.extend(digests);
            digests = prefix;
            hashes_from = missing.start;
            if checks_from >= known {
                checks.clear();
                checks_from = known;
            } else {
                checks.truncate(known - checks_from);
            }
            if missing.start < checks_from {
                let mut pc = fill_checks;
                pc.extend(checks);
                checks = pc;
                checks_from = missing.start;
            }
        } else if checks_from >= known {
            checks.clear();
            checks_from = known;
            if known < planted_chunks.as_ref().map_or(0, |(n, _)| *n)
                && let Some((_, chunks)) = planted_chunks.take()
            {
                let mut rest = Vec::with_capacity(known);
                for chunk in chunks {
                    if let Some(cc) = chunk.cached_checks() {
                        let take = (known - rest.len()).min(cc.len());
                        rest.extend_from_slice(&cc[..take]);
                        if rest.len() >= known {
                            break;
                        }
                    }
                }
                if rest.len() == known {
                    checks = rest;
                    checks_from = 0;
                }
            }
        } else {
            checks.truncate(known - checks_from);
        }
        for d in fresh {
            checks.push(d.check);
            digests.push(d);
        }
        let len = hashes_from + digests.len();
        kept.truncate(known);
        if stamp.is_some() {
            kept.clear();
            kept.shrink_to_fit();
        } else {
            kept.extend(ids.map(pack_id));
        }
        assert!(at >= hashes_from);
        let mut marks: Vec<Mark> = marks.into_iter().filter(|m| m.0 < at).collect();
        if cs.is_none() && checks_from == 0 && at <= checks.len() {
            let mut h = Xxh64::default();
            for c in &checks[..at] {
                h.update(&c.to_le_bytes());
            }
            cs = Some(h);
        }
        for (off, d) in digests[at - hashes_from..].iter().enumerate() {
            let idx = at + off;
            let marked = d.marked();
            if marked || (idx > 0 && idx % CHAIN_MARK_EVERY == 0) {
                marks.push(Mark::new(idx, &read, &sent, cs.clone(), marked));
            }
            read.update(d.read.as_bytes());
            sent.update(d.sent.as_bytes());
            if let Some(h) = &mut cs {
                match idx.checked_sub(checks_from).and_then(|i| checks.get(i)) {
                    Some(&c) => {
                        h.update(&c.to_le_bytes());
                    }
                    None => cs = None,
                }
            }
        }
        let checks_hash = cs;
        assert_eq!(len, checks_from + checks.len());
        if digests.len() >= 2 * CHAIN_MARK_EVERY {
            let keep = hashes_from + digests.len() - CHAIN_MARK_EVERY;
            if let Some(m) = marks
                .iter()
                .rev()
                .find(|m| m.0 > hashes_from && m.0 <= keep)
            {
                digests.drain(..m.0 - hashes_from);
                hashes_from = m.0;
                shrink_cap(&mut digests);
                if checks_hash.is_some() && m.3.is_some() && m.0 > checks_from {
                    checks.drain(..m.0 - checks_from);
                    checks_from = m.0;
                    shrink_cap(&mut checks);
                }
                if marks.capacity() > marks.len().saturating_mul(2).max(64) {
                    marks.shrink_to_fit();
                }
            }
        }
        Self {
            hashes_from,
            digests,
            checks_from,
            checks,
            checks_hash,
            planted_chunks,
            ids: kept,
            len,
            stamp,
            read,
            sent,
            marks,
        }
    }
    pub(crate) fn seed(&self, claims_short: bool) -> Option<Vec<u8>> {
        let count = self.len;
        if count == 0 || self.checks_from + self.checks.len() != count {
            return None;
        }
        let print = match &self.checks_hash {
            Some(h) => h.finish(),
            None if self.checks_from == 0 => fingerprint(&self.checks),
            None => {
                let (pc, chunks) = self.planted_chunks.as_ref()?;
                if *pc != self.checks_from {
                    return None;
                }
                let (mut h, mut seen) = (Xxh64::default(), 0);
                for chunk in chunks {
                    for c in chunk.cached_checks()?.iter() {
                        h.update(&c.to_le_bytes());
                        seen += 1;
                    }
                }
                if seen != self.checks_from {
                    return None;
                }
                for c in &self.checks {
                    h.update(&c.to_le_bytes());
                }
                h.finish()
            }
        };
        let latest = self
            .marks
            .iter()
            .rev()
            .find(|m| m.0 % CHAIN_MARK_EVERY == 0);
        let kept: Vec<_> = self
            .marks
            .iter()
            .filter(|m| m.4 || latest.is_some_and(|l| l.0 == m.0))
            .collect();
        let mut seed = vec![SEED_TAG];
        put_u64(
            &mut seed,
            (if claims_short { count - 1 } else { count }) as u64,
        );
        put_u64(&mut seed, print);
        put_bytes(&mut seed, &self.read.state());
        put_bytes(&mut seed, &self.sent.state());
        put_u64(&mut seed, kept.len() as u64);
        for m in kept {
            put_u64(&mut seed, m.0 as u64);
            put_bytes(&mut seed, &m.1);
            put_bytes(&mut seed, &m.2);
        }
        Some(seed)
    }
    pub(crate) fn seeded<M: WireMessage>(
        seed: &[u8],
        verify: bool,
        messages: &[M],
        body: Option<&CachedBody>,
        encode: &dyn Fn(&crate::Message) -> Result<String, ClaudeError>,
    ) -> Result<Option<Self>, ClaudeError> {
        let parsed = (|| {
            let mut r = SeedReader(seed);
            if r.take(1)? != [SEED_TAG] {
                return None;
            }
            let (count, print) = (r.usize()?, r.word()?);
            let (read, sent, n) = (r.hasher()?, r.hasher()?, r.usize()?);
            let mut marks = Vec::with_capacity(n);
            for _ in 0..n {
                let (at, mr, ms) = (r.usize()?, r.hasher()?, r.hasher()?);
                if at >= count || marks.last().is_some_and(|l: &Mark| l.0 >= at) {
                    return None;
                }
                marks.push(Mark::new(at, &mr, &ms, None, false));
            }
            r.0.is_empty().then_some((count, print, read, sent, marks))
        })();
        let Some((count, print, read, sent, marks)) = parsed else {
            return Ok(None);
        };
        if count == 0 || count > messages.len() {
            return Ok(None);
        }
        let ids = messages[..count]
            .iter()
            .map(|m| pack_id(m.wire_id()))
            .collect();
        let mut out = Self {
            hashes_from: count,
            ids,
            len: count,
            read,
            sent,
            marks,
            ..Self::default()
        };
        if let Some(c) = body
            && let Some((pc, st, sc, sp)) = c.planted
            && sc == count
            && sp == print
            && st <= count
            && c.sealed.len() >= pc
            && c.sealed_messages >= st
        {
            let chunks: Option<Vec<_>> = c.sealed[..pc]
                .iter()
                .map(|x| match x {
                    SealedChunk::External(e) => Some(Arc::clone(e)),
                    SealedChunk::Plain(_, _) => None,
                })
                .collect();
            if let Some(chunks) = chunks {
                out.checks_from = st;
                out.planted_chunks = Some((st, chunks));
                for m in &messages[st..count] {
                    out.checks.push(m.wire_check(encode)?);
                }
                return Ok(Some(out));
            }
        }
        let known = body.map_or(&[][..], |c| &c.checks[..c.checks.len().min(count)]);
        let mut slices = body.map(|c| c.message_slices().skip(known.len()));
        out.checks.reserve(count);
        out.checks.extend_from_slice(known);
        for m in &messages[known.len()..count] {
            let ck = match slices.as_mut().and_then(|s| s.next().flatten()) {
                Some(s) => crate::message_check(s),
                None => m.wire_check(encode)?,
            };
            out.checks.push(ck);
        }
        Ok((!verify || fingerprint(&out.checks) == print).then_some(out))
    }
}

#[derive(Default)]
struct Layouts {
    ids: Vec<usize>,
    len: usize,
    runs: Vec<(usize, MessageLayout)>,
    stamp: Option<WireStamp>,
}

pub trait WireChunkStore: Send + Sync {
    fn put(&self, id: u64, bytes: &[u8]) -> bool;
    fn get(&self, id: u64) -> Option<Arc<str>>;
    fn read_range(&self, id: u64, range: Range<usize>) -> Option<String> {
        self.get(id)?.get(range).map(str::to_owned)
    }
    fn drop_chunk(&self, id: u64);
}

struct SectionChecks {
    ends: Arc<[u32]>,
    checks: OnceLock<Box<[u64]>>,
    hits: AtomicU32,
    spilled: OnceLock<ExternalBlob>,
}
enum Source {
    Wire(Arc<dyn WireChunkStore>),
    Blob(ExternalBlob),
    Frame(Arc<ExternalBlob>),
    Section(SectionBytes, Range<usize>, Arc<SectionChecks>),
}

pub struct ExternalChunk {
    id: u64,
    len: usize,
    source: Source,
}
impl ExternalChunk {
    #[must_use]
    pub fn new(id: u64, len: usize, store: Arc<dyn WireChunkStore>) -> Self {
        Self {
            id,
            len,
            source: Source::Wire(store),
        }
    }
    #[must_use]
    pub fn from_blob(blob: ExternalBlob) -> Self {
        Self {
            id: blob.id(),
            len: blob.len(),
            source: Source::Blob(blob),
        }
    }
    #[must_use]
    pub fn from_frame(blob: ExternalBlob, plain_len: usize) -> Self {
        Self {
            id: blob.id(),
            len: plain_len,
            source: Source::Frame(Arc::new(blob)),
        }
    }
    fn from_section(
        id: u64,
        s: SectionBytes,
        r: Range<usize>,
        len: usize,
        ends: Arc<[u32]>,
    ) -> Self {
        let sc = SectionChecks {
            ends,
            checks: OnceLock::new(),
            hits: AtomicU32::new(0),
            spilled: OnceLock::new(),
        };
        Self {
            id,
            len,
            source: Source::Section(s, r, Arc::new(sc)),
        }
    }
    pub(crate) fn frame_blob(&self) -> Option<Arc<ExternalBlob>> {
        match &self.source {
            Source::Frame(b) => Some(Arc::clone(b)),
            _ => None,
        }
    }
    pub(crate) fn section_frame(&self) -> Option<(SectionBytes, Range<usize>)> {
        match &self.source {
            Source::Section(s, r, _) => Some((s.clone(), r.clone())),
            _ => None,
        }
    }
    pub(crate) fn is_wire_store(&self) -> bool {
        matches!(self.source, Source::Wire(_))
    }
    pub(crate) fn spilled_blob(&self) -> Option<&ExternalBlob> {
        match &self.source {
            Source::Blob(b) => Some(b),
            Source::Section(_, _, c) => c.spilled.get(),
            _ => None,
        }
    }
    pub(crate) fn cached_checks(&self) -> Option<Box<[u64]>> {
        let Source::Section(s, r, c) = &self.source else {
            return None;
        };
        if let Some(ex) = c.checks.get() {
            return Some(ex.clone());
        }
        let plain = inflate(&s.read(r.clone())?, self.len)?;
        let out = compute_chunk_checks(&plain, &c.ends)?;
        let _ = c.checks.set(out.clone());
        Some(out)
    }
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
    #[must_use]
    pub fn read(&self) -> Option<Arc<str>> {
        if let Source::Wire(s) = &self.source {
            return s.get(self.id);
        }
        String::from_utf8(self.read_bytes()?).ok().map(Arc::from)
    }
    #[must_use]
    pub fn read_range(&self, range: Range<usize>) -> Option<String> {
        let bytes = match &self.source {
            Source::Wire(s) => return s.read_range(self.id, range),
            Source::Blob(b) => {
                let mut buf = vec![0; range.end.checked_sub(range.start)?];
                b.read_at(range.start, &mut buf).then_some(buf)?
            }
            Source::Frame(_) | Source::Section(_, _, _) => self.read_bytes()?.get(range)?.to_vec(),
        };
        String::from_utf8(bytes).ok()
    }
    #[must_use]
    pub fn read_bytes(&self) -> Option<Vec<u8>> {
        match &self.source {
            Source::Wire(s) => s.get(self.id).map(|t| t.as_bytes().to_vec()),
            Source::Blob(b) => b.read(),
            Source::Frame(b) => inflate(&b.read()?, self.len),
            Source::Section(s, r, _) => inflate(&s.read(r.clone())?, self.len),
        }
    }
    pub fn read_bytes_into(&self, dst: &mut Vec<u8>) -> bool {
        self.read_bytes_into_with(dst, &mut StreamingDecoder::default())
    }
    pub(crate) fn read_bytes_into_with(
        &self,
        dst: &mut Vec<u8>,
        dec: &mut StreamingDecoder,
    ) -> bool {
        match &self.source {
            Source::Wire(s) => {
                let Some(t) = s.get(self.id) else {
                    return false;
                };
                dst.clear();
                dst.extend_from_slice(t.as_bytes());
                true
            }
            Source::Blob(b) => {
                sized(dst, b.len());
                b.read_at(0, dst)
            }
            Source::Frame(b) => b
                .read()
                .is_some_and(|f| inflate_with(&f, self.len, dst, dec)),
            Source::Section(s, r, c) => {
                if let Some(b) = c.spilled.get() {
                    sized(dst, b.len());
                    return b.read_at(0, dst);
                }
                let Some(f) = s.read(r.clone()) else {
                    return false;
                };
                if !inflate_with(&f, self.len, dst, dec) {
                    return false;
                }
                if c.hits.fetch_add(1, Ordering::Relaxed) >= 1
                    && SPILL_WIRE_CHUNKS
                    && c.spilled.get().is_none()
                    && let Some(b) = nanocode_sync::external_put_uncompressed_raw(dst)
                {
                    let _ = c.spilled.set(b);
                }
                true
            }
        }
    }
}
pub(crate) fn sized(dst: &mut Vec<u8>, len: usize) {
    if dst.capacity() < len {
        *dst = vec![0; len];
    } else {
        dst.resize(len, 0);
    }
}
impl fmt::Debug for ExternalChunk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalChunk")
            .field("id", &self.id)
            .field("len", &self.len)
            .finish()
    }
}
impl Drop for ExternalChunk {
    fn drop(&mut self) {
        if let Source::Wire(s) = &self.source {
            s.drop_chunk(self.id);
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum SealedChunk {
    Plain(u64, Arc<str>),
    External(Arc<ExternalChunk>),
}
impl SealedChunk {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Plain(_, c) => c.len(),
            Self::External(c) => c.len(),
        }
    }
    pub(crate) fn read(&self) -> Option<Arc<str>> {
        match self {
            Self::Plain(_, c) => Some(Arc::clone(c)),
            Self::External(c) => c.read(),
        }
    }
}

enum WireBodyFrame {
    Inline(Arc<[u8]>),
    External(Arc<ExternalBlob>),
    Section(SectionBytes, Range<usize>),
}
pub struct WireBodySection {
    head: [u8; WIRE_BODY_HEAD],
    table: Vec<u8>,
    ends: Vec<u8>,
    seed: Vec<u8>,
    frames: Vec<WireBodyFrame>,
    frames_len: u64,
    tail_len: u64,
    checks: Option<Box<[u64]>>,
}
impl WireBodySection {
    #[must_use]
    pub fn message_checks(&self) -> Option<&[u64]> {
        self.checks.as_deref()
    }
    #[must_use]
    pub fn regions(&self) -> Vec<(u64, Option<u64>)> {
        let ta = self.head.len() as u64;
        let start = ta + (self.table.len() + self.ends.len() + self.seed.len()) as u64;
        let held = if self.tail_len == 0 {
            self.table.len()
        } else {
            self.table.len().saturating_sub(WIRE_BODY_CHUNK)
        };
        let cut = (self.tail_len > 0).then(|| start + self.frames_len - self.tail_len);
        vec![(ta, Some(ta + held as u64)), (start, cut)]
    }
    #[must_use]
    pub fn len(&self) -> u64 {
        (self.head.len() + self.table.len() + self.ends.len() + self.seed.len()) as u64
            + self.frames_len
    }
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.frames_len == 0
    }
    #[must_use]
    pub fn parts(&self) -> [u64; 4] {
        [
            (self.head.len() + self.table.len()) as u64,
            self.ends.len() as u64,
            self.seed.len() as u64,
            self.frames_len,
        ]
    }
    pub fn write_into<E>(&self, w: &mut dyn FnMut(&[u8]) -> Result<(), E>) -> Result<(), E> {
        w(&self.head)?;
        w(&self.table)?;
        w(&self.ends)?;
        w(&self.seed)?;
        for f in &self.frames {
            match f {
                WireBodyFrame::Inline(b) => w(b)?,
                WireBodyFrame::External(b) => w(&b.read().expect("external frame"))?,
                WireBodyFrame::Section(s, r) => w(&s.read(r.clone()).expect("section frame"))?,
            }
        }
        Ok(())
    }
}

fn inflate(frame: &[u8], size: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(size);
    inflate_with(frame, size, &mut out, &mut StreamingDecoder::default()).then_some(out)
}
pub(crate) fn inflate_with(
    frame: &[u8],
    size: usize,
    dst: &mut Vec<u8>,
    dec: &mut StreamingDecoder,
) -> bool {
    let opts = DecoderOptions {
        max_output_size: Some(size),
        single_frame: true,
        ..DecoderOptions::default()
    };
    dec.decompress_into(frame, opts, None, dst).is_ok() && dst.len() == size
}
fn compute_chunk_checks(plain: &[u8], ends: &[u32]) -> Option<Box<[u64]>> {
    let text = std::str::from_utf8(plain).ok()?;
    let (mut out, mut start) = (Vec::with_capacity(ends.len()), 0);
    for &e in ends {
        let e = e as usize;
        if start > 0 && plain.get(start - 1) != Some(&b',') {
            return None;
        }
        out.push(crate::message_check(text.get(start..e)?));
        start = e + 1;
    }
    (start.saturating_sub(1) == plain.len()).then(|| out.into_boxed_slice())
}
fn walk_ranges(
    first_end: usize,
    total: usize,
    mut next_at: impl FnMut(usize, usize) -> Option<Range<usize>>,
) -> Option<(Vec<Range<usize>>, Vec<u32>)> {
    let (mut end, mut ranges, mut ends) =
        (first_end, vec![0..first_end], vec![wire_end(first_end)]);
    while end < total {
        let r = next_at(ranges.len(), end)?;
        if r.start != end + 1 {
            return None;
        }
        end = r.end;
        ends.push(wire_end(end));
        ranges.push(r);
    }
    (end == total && (ranges.len() > 1 || total >= CHUNK_TARGET)).then_some((ranges, ends))
}
fn spill_and_adopt<M: WireMessage>(
    bytes: &[u8],
    text: &str,
    ranges: &[Range<usize>],
    msgs: &[M],
    store: Option<&Arc<dyn WireChunkStore>>,
    fallback: impl FnOnce(u64) -> SealedChunk,
) -> SealedChunk {
    let id = next_sealed_id();
    let handle = if let Some(s) = store.filter(|s| s.put(id, bytes)) {
        Some(Arc::new(ExternalChunk::new(id, bytes.len(), Arc::clone(s))))
    } else if store.is_none() && SPILL_WIRE_CHUNKS {
        nanocode_sync::external_put_uncompressed_raw(bytes)
            .map(|b| Arc::new(ExternalChunk::from_blob(b)))
    } else {
        None
    };
    if let Some(h) = handle {
        for (i, r) in ranges.iter().enumerate() {
            msgs[i].adopt_wire_external(Arc::clone(&h), r.clone(), &text[r.clone()]);
        }
        return SealedChunk::External(h);
    }
    fallback(id)
}
fn push_table_entry(
    t: &mut Vec<u8>,
    off: u64,
    flen: usize,
    plen: usize,
    first: u32,
    count: usize,
) -> Option<u32> {
    let c = u32::try_from(count).ok()?;
    put_u64(t, off);
    put_u32(t, flen)?;
    put_u32(t, plen)?;
    t.extend_from_slice(&first.to_le_bytes());
    t.extend_from_slice(&c.to_le_bytes());
    Some(c)
}

struct SealedMeta(usize, Arc<[u32]>, Option<Arc<[u8]>>);

#[derive(Default)]
pub(crate) struct CachedBody {
    sealed: Vec<SealedChunk>,
    frozen: Option<Arc<[SealedChunk]>>,
    meta: Vec<SealedMeta>,
    sealed_bytes: usize,
    sealed_messages: usize,
    tail: Arc<String>,
    tail_ranges: Vec<Range<usize>>,
    ids: Vec<usize>,
    checks: Vec<u64>,
    planted: Option<(usize, usize, usize, u64)>,
    stamp: Option<WireStamp>,
}
impl CachedBody {
    fn total_messages(&self) -> usize {
        self.sealed_messages + self.tail_ranges.len()
    }
    pub(crate) fn known_stamped<M: WireMessage>(&self, msgs: &[M], s: Option<WireStamp>) -> usize {
        known_prefix(self.stamp, self.total_messages(), &self.ids, msgs, s)
    }
    pub(crate) fn set_stamp(&mut self, stamp: Option<WireStamp>) {
        self.stamp = stamp;
        if stamp.is_some() && !self.ids.is_empty() {
            self.ids.clear();
            self.ids.shrink_to_fit();
        }
    }
    fn owned_tail(&mut self, keep: usize) -> &mut String {
        if Arc::get_mut(&mut self.tail).is_none() {
            self.tail = Arc::new(self.tail[..keep].to_owned());
        }
        Arc::get_mut(&mut self.tail).expect("owned tail")
    }
    fn push_sealed<M: WireMessage>(
        &mut self,
        sealed: SealedChunk,
        count: usize,
        ends: Arc<[u32]>,
        frame: Option<Arc<[u8]>>,
        msgs: Option<&[M]>,
    ) {
        self.sealed_bytes += sealed.len() + usize::from(!self.sealed.is_empty());
        self.sealed_messages += count;
        self.sealed.push(sealed);
        self.frozen = None;
        self.meta.push(SealedMeta(count, ends, frame));
        if self.stamp.is_none()
            && let Some(ms) = msgs
        {
            self.ids.extend(ms.iter().map(|m| pack_id(m.wire_id())));
        }
    }
    pub(crate) fn truncate(&mut self, at: usize) -> usize {
        self.checks.truncate(at);
        if self.planted.is_some_and(|(_, tot, _, _)| at < tot) {
            self.planted = None;
        }
        let len = self.total_messages();
        if at >= len {
            return len;
        }
        if at >= self.sealed_messages {
            let kt = at - self.sealed_messages;
            let kb = if kt == 0 {
                0
            } else {
                self.tail_ranges[kt - 1].end
            };
            if kb < self.tail.len() {
                self.owned_tail(kb).truncate(kb);
            }
            self.tail_ranges.truncate(kt);
            self.ids.truncate(at);
            return at;
        }
        if let Some(t) = Arc::get_mut(&mut self.tail) {
            t.clear();
        } else if !self.tail.is_empty() {
            self.tail = Arc::new(String::new());
        }
        self.tail_ranges.clear();
        while self.sealed_messages > at {
            let c = self.sealed.pop().expect("sealed");
            let m = self.meta.pop().expect("meta");
            self.sealed_messages -= m.0;
            self.sealed_bytes -= c.len() + usize::from(!self.sealed.is_empty());
            self.frozen = None;
        }
        self.ids.truncate(self.sealed_messages);
        self.checks.truncate(self.sealed_messages);
        self.sealed_messages
    }
    fn planted<M: WireMessage>(
        section: &SectionBytes,
        seed: &[u8],
        messages: &[M],
        store: Option<&Arc<dyn WireChunkStore>>,
    ) -> Option<Self> {
        let head = section.read(0..WIRE_BODY_HEAD.min(section.len()))?;
        let fl = WIRE_BODY_HEAD
            .checked_add(le_u32(&head, 4)?.checked_mul(WIRE_BODY_CHUNK)?)?
            .checked_add(le_u32(&head, 12)?)?
            .checked_add(le_u32(&head, 16)?)?;
        let front = section.read(0..fl.min(section.len()))?;
        let b: &[u8] = &front;
        if b.first() != Some(&WIRE_BODY_VERSION) {
            return None;
        }
        let (chunks, total) = (le_u32(b, 4)?, le_u32(b, 8)?);
        let lens_at = WIRE_BODY_HEAD.checked_add(chunks.checked_mul(WIRE_BODY_CHUNK)?)?;
        let seed_at = lens_at.checked_add(le_u32(b, 12)?)?;
        let frames_at = seed_at.checked_add(le_u32(b, 16)?)?;
        if frames_at.checked_add(le_u64(b, 20)?)? != section.len()
            || b.get(seed_at..frames_at)? != seed
        {
            return None;
        }
        let lengths = inflate(&b[lens_at..seed_at], total.checked_mul(4)?)?;
        let mut body = Self::default();
        let lazy = parse_seed_head(seed).filter(|&(sc, _)| sc >= total && sc <= messages.len());
        for chunk in 0..chunks {
            let e = WIRE_BODY_HEAD + chunk * WIRE_BODY_CHUNK;
            let (first, count) = (le_u32(b, e + 16)?, le_u32(b, e + 20)?);
            if first != body.sealed_messages || count == 0 {
                return None;
            }
            if first + count > messages.len() {
                if lazy.is_some() {
                    return None;
                }
                break;
            }
            let fa = frames_at.checked_add(le_u64(b, e)?)?;
            let (flen, plen) = (le_u32(b, e + 8)?, le_u32(b, e + 12)?);
            let fe = fa.checked_add(flen)?;
            if fe > section.len() {
                return None;
            }
            let raw_lens = lengths
                .get(first * 4..(first + count) * 4)?
                .as_chunks::<4>()
                .0;
            let (mut ranges, mut ends, mut end) =
                (Vec::with_capacity(count), Vec::with_capacity(count), 0usize);
            for (i, l) in raw_lens.iter().enumerate() {
                let s = if i == 0 { 0 } else { end + 1 };
                end = s.checked_add(usize::try_from(u32::from_le_bytes(*l)).ok()?)?;
                ends.push(u32::try_from(end).ok()?);
                ranges.push(s..end);
            }
            if end != plen {
                return None;
            }
            let ends: Arc<[u32]> = Arc::from(ends);
            let slice = &messages[first..first + count];
            if lazy.is_some() {
                let h = ExternalChunk::from_section(
                    next_sealed_id(),
                    section.clone(),
                    fa..fe,
                    plen,
                    Arc::clone(&ends),
                );
                body.push_sealed(
                    SealedChunk::External(Arc::new(h)),
                    count,
                    ends,
                    None,
                    Some(slice),
                );
                continue;
            }
            let frame = section.read(fa..fe)?;
            let plain_bytes = inflate(&frame, plen)?;
            let plain_str = std::str::from_utf8(&plain_bytes).ok()?;
            for (i, r) in ranges.iter().enumerate() {
                if i > 0 && plain_bytes.get(r.start - 1) != Some(&b',') {
                    return None;
                }
                body.checks
                    .push(crate::message_check(plain_str.get(r.clone())?));
            }
            let sealed = spill_and_adopt(&plain_bytes, plain_str, &ranges, slice, store, |id| {
                let plain: Arc<str> = Arc::from(plain_str);
                for (i, r) in ranges.iter().enumerate() {
                    if let Some(s) = SharedStr::slice(Arc::clone(&plain), r.clone()) {
                        slice[i].adopt_wire(s);
                    }
                }
                SealedChunk::Plain(id, plain)
            });
            let kf = matches!(sealed, SealedChunk::Plain(_, _)).then(|| Arc::from(frame.as_ref()));
            body.push_sealed(sealed, count, ends, kf, Some(slice));
        }
        if let Some((sc, sp)) = lazy {
            return (body.sealed_messages == total && !body.sealed.is_empty()).then(|| {
                body.planted = Some((body.sealed.len(), total, sc, sp));
                body
            });
        }
        (!body.sealed.is_empty()).then_some(body)
    }
    pub(crate) fn try_adopt_chunk<M: WireMessage>(
        &mut self,
        msgs: &[M],
        at: usize,
        store: Option<&Arc<dyn WireChunkStore>>,
    ) -> usize {
        if !self.tail.is_empty() {
            return 0;
        }
        if let Some((c, r0)) = msgs.get(at).and_then(WireMessage::external_wire)
            && r0.start == 0
            && !c.is_empty()
        {
            let Some((ranges, ends)) = walk_ranges(r0.end, c.len(), |off, _| {
                let (nc, nr) = msgs.get(at + off)?.external_wire()?;
                (nc.id() == c.id()).then_some(nr)
            }) else {
                return 0;
            };
            let n = ranges.len();
            self.push_sealed(
                SealedChunk::External(c),
                n,
                Arc::from(ends),
                None,
                Some(&msgs[at..at + n]),
            );
            return n;
        }
        let Some(first) = msgs.get(at).and_then(WireMessage::shared_wire) else {
            return 0;
        };
        let owner = Arc::clone(first.owner());
        if first.range().start != 0 || owner.is_empty() {
            return 0;
        }
        let Some((ranges, ends)) = walk_ranges(first.range().end, owner.len(), |off, end| {
            if owner.as_bytes().get(end) != Some(&b',') {
                return None;
            }
            let next = msgs.get(at + off)?.shared_wire()?;
            Arc::ptr_eq(next.owner(), &owner).then(|| next.range())
        }) else {
            return 0;
        };
        let n = ranges.len();
        let slice = &msgs[at..at + n];
        let sealed = spill_and_adopt(owner.as_bytes(), &owner, &ranges, slice, store, |id| {
            SealedChunk::Plain(id, Arc::clone(&owner))
        });
        self.push_sealed(sealed, n, Arc::from(ends), None, Some(slice));
        n
    }
    fn message_slices(&self) -> impl Iterator<Item = Option<&str>> + '_ {
        self.sealed
            .iter()
            .zip(&self.meta)
            .flat_map(|(c, m)| {
                let it: Box<dyn Iterator<Item = Option<&str>> + '_> = match c {
                    SealedChunk::Plain(_, t) => {
                        let mut s = 0;
                        Box::new(m.1.iter().map(move |&e| {
                            let r = t.get(s..e as usize);
                            s = e as usize + 1;
                            r
                        }))
                    }
                    SealedChunk::External(_) => Box::new(std::iter::repeat_n(None, m.0)),
                };
                it
            })
            .chain(self.tail_ranges.iter().map(|r| self.tail.get(r.clone())))
    }
    pub(crate) fn try_adopt_cold_run<M: WireMessage>(
        &mut self,
        msgs: &[M],
        at: usize,
        store: Option<&Arc<dyn WireChunkStore>>,
    ) -> usize {
        let len = self.tail.len();
        let mut ranges = Vec::new();
        let added = M::append_cold_run(msgs, at, self.owned_tail(len), &mut ranges);
        if added == 0 {
            return 0;
        }
        if !self.checks.is_empty() && self.checks.len() == self.total_messages() {
            self.checks.extend(
                ranges
                    .iter()
                    .map(|r| crate::message_check(&self.tail[r.clone()])),
            );
        }
        self.tail_ranges.extend(ranges);
        if self.stamp.is_none() {
            self.ids
                .extend(msgs[at..at + added].iter().map(|m| pack_id(m.wire_id())));
        }
        if self.tail.len() >= CHUNK_TARGET {
            self.seal_tail(msgs, store);
        }
        added
    }
    pub(crate) fn append<M: WireMessage>(
        &mut self,
        json: &str,
        id: Option<u64>,
        msgs: &[M],
        store: Option<&Arc<dyn WireChunkStore>>,
    ) {
        let len = self.tail.len();
        let tail = self.owned_tail(len);
        if !tail.is_empty() {
            tail.push(',');
        }
        let start = tail.len();
        tail.push_str(json);
        let end = tail.len();
        self.tail_ranges.push(start..end);
        if self.stamp.is_none() {
            self.ids.push(pack_id(id));
        }
        if self.tail.len() >= CHUNK_TARGET {
            self.seal_tail(msgs, store);
        }
    }
    fn seal_tail<M: WireMessage>(&mut self, msgs: &[M], store: Option<&Arc<dyn WireChunkStore>>) {
        let chunk: Arc<str> = if let Some(t) = Arc::get_mut(&mut self.tail) {
            Arc::from(std::mem::take(t))
        } else {
            let c = Arc::from(self.tail.as_str());
            self.tail = Arc::new(String::new());
            c
        };
        let ranges = std::mem::take(&mut self.tail_ranges);
        let count = ranges.len();
        let ends: Arc<[u32]> = ranges.iter().map(|r| wire_end(r.end)).collect();
        let slice = &msgs[self.sealed_messages..self.sealed_messages + count];
        let sealed = spill_and_adopt(chunk.as_bytes(), &chunk, &ranges, slice, store, |id| {
            for (i, r) in ranges.iter().enumerate() {
                if let Some(s) = SharedStr::slice(Arc::clone(&chunk), r.clone()) {
                    slice[i].adopt_wire(s);
                }
            }
            SealedChunk::Plain(id, Arc::clone(&chunk))
        });
        self.push_sealed::<M>(sealed, count, ends, None, None);
    }
    fn fill_checks(&mut self) -> Option<()> {
        let mut first = 0;
        for (c, m) in self.sealed.iter().zip(&self.meta) {
            if first + m.0 <= self.checks.len() {
                first += m.0;
                continue;
            }
            if let SealedChunk::External(e) = c
                && let Some(cc) = e.cached_checks()
                && cc.len() == m.0
            {
                self.checks
                    .extend_from_slice(&cc[self.checks.len() - first..]);
                first += m.0;
                continue;
            }
            let text = c.read()?;
            let mut s = 0;
            for (at, &e) in m.1.iter().enumerate() {
                let e = e as usize;
                if first + at == self.checks.len() {
                    self.checks.push(crate::message_check(text.get(s..e)?));
                }
                s = e + 1;
            }
            first += m.0;
        }
        let known = self.checks.len().checked_sub(self.sealed_messages)?;
        for r in self.tail_ranges.iter().skip(known) {
            self.checks
                .push(crate::message_check(self.tail.get(r.clone())?));
        }
        Some(())
    }
    fn wire_body(&mut self, seed: Vec<u8>, budget: Option<u64>) -> Option<WireBodySection> {
        let has_tail = !self.tail.is_empty() && !self.tail_ranges.is_empty();
        if self.sealed.is_empty() && !has_tail {
            return None;
        }
        let cc = self.sealed.len() + usize::from(has_tail);
        let (mut table, mut frames) = (
            Vec::with_capacity(cc * WIRE_BODY_CHUNK),
            Vec::with_capacity(cc),
        );
        let (mut flen_tot, mut tail_len, mut first, mut scratch) =
            (0_u64, 0_u64, 0_u32, Vec::new());
        let pack =
            |data: &[u8], slot: Option<&mut Option<Arc<[u8]>>>| -> Option<(usize, WireBodyFrame)> {
                let f: Arc<[u8]> = nanocode_zstd::compress(data, WIRE_BODY_FRAME_LEVEL)
                    .ok()?
                    .into();
                let n = f.len();
                if let Some(s) = slot {
                    *s = Some(Arc::clone(&f));
                    return Some((n, WireBodyFrame::Inline(f)));
                }
                match nanocode_sync::external_put_uncompressed_raw(&f) {
                    Some(b) => Some((n, WireBodyFrame::External(Arc::new(b)))),
                    None => Some((n, WireBodyFrame::Inline(f))),
                }
            };
        for (c, m) in self.sealed.iter().zip(self.meta.iter_mut()) {
            let (fl, wf) = match (m.2.as_ref(), c) {
                (Some(f), _) => (f.len(), WireBodyFrame::Inline(Arc::clone(f))),
                (None, SealedChunk::External(e)) if e.section_frame().is_some() => {
                    let (s, r) = e.section_frame()?;
                    (r.len(), WireBodyFrame::Section(s, r))
                }
                (None, SealedChunk::External(e)) if e.frame_blob().is_some() => {
                    let b = e.frame_blob()?;
                    (b.len(), WireBodyFrame::External(b))
                }
                (None, SealedChunk::Plain(_, t)) => {
                    pack(t.as_bytes(), (cc <= 4).then_some(&mut m.2))?
                }
                (None, SealedChunk::External(e)) => {
                    if !e.read_bytes_into(&mut scratch) {
                        return None;
                    }
                    pack(&scratch, None)?
                }
            };
            first += push_table_entry(&mut table, flen_tot, fl, c.len(), first, m.0)?;
            flen_tot += fl as u64;
            frames.push(wf);
            if budget.is_some_and(|l| flen_tot >= l) {
                return None;
            }
        }
        if has_tail {
            let f: Arc<[u8]> = nanocode_zstd::compress(self.tail.as_bytes(), WIRE_BODY_FRAME_LEVEL)
                .ok()?
                .into();
            first += push_table_entry(
                &mut table,
                flen_tot,
                f.len(),
                self.tail.len(),
                first,
                self.tail_ranges.len(),
            )?;
            tail_len = f.len() as u64;
            flen_tot += tail_len;
            frames.push(WireBodyFrame::Inline(f));
        }
        let mut ends = Vec::with_capacity((self.sealed_messages + self.tail_ranges.len()) * 4);
        for m in &self.meta {
            let mut s = 0_u32;
            for &e in m.1.iter() {
                ends.extend_from_slice(&(e - s).to_le_bytes());
                s = e + 1;
            }
        }
        if has_tail {
            for r in &self.tail_ranges {
                put_u32(&mut ends, r.end - r.start)?;
            }
        }
        let ends = nanocode_zstd::compress(&ends, WIRE_BODY_FRAME_LEVEL).ok()?;
        let tot = (WIRE_BODY_HEAD + table.len() + ends.len() + seed.len()) as u64 + flen_tot;
        if budget.is_some_and(|l| tot >= l) {
            return None;
        }
        if self.checks.len() < first as usize && self.fill_checks().is_none() {
            self.checks.clear();
        }
        let checks =
            (self.checks.len() == first as usize).then(|| std::mem::take(&mut self.checks).into());
        let mut head = [0_u8; WIRE_BODY_HEAD];
        head[0] = WIRE_BODY_VERSION;
        head[4..8].copy_from_slice(&u32::try_from(cc).ok()?.to_le_bytes());
        head[8..12].copy_from_slice(&first.to_le_bytes());
        head[12..16].copy_from_slice(&u32::try_from(ends.len()).ok()?.to_le_bytes());
        head[16..20].copy_from_slice(&u32::try_from(seed.len()).ok()?.to_le_bytes());
        head[20..28].copy_from_slice(&flen_tot.to_le_bytes());
        Some(WireBodySection {
            head,
            table,
            ends,
            seed,
            frames,
            frames_len: flen_tot,
            tail_len,
            checks,
        })
    }
    pub(crate) fn len(&self) -> usize {
        match (self.sealed.is_empty(), self.tail.is_empty()) {
            (true, _) => self.tail.len(),
            (false, true) => self.sealed_bytes,
            (false, false) => self.sealed_bytes + 1 + self.tail.len(),
        }
    }
    pub(crate) fn snapshot(&mut self) -> (Arc<[SealedChunk]>, Arc<String>, usize) {
        let s = self
            .frozen
            .get_or_insert_with(|| Arc::from(self.sealed.as_slice()))
            .clone();
        (s, Arc::clone(&self.tail), self.len())
    }
}

#[derive(Default)]
pub struct ImageCache {
    ids: Vec<usize>,
    len: usize,
    non_zero: Vec<(usize, u32)>,
    sizes: Vec<usize>,
    total: usize,
    stamp: Option<WireStamp>,
}
impl ImageCache {
    pub fn known<M: WireMessage>(&self, msgs: &[M]) -> usize {
        self.known_stamped(msgs, None)
    }
    pub fn known_stamped<M: WireMessage>(&self, msgs: &[M], s: Option<WireStamp>) -> usize {
        known_prefix(self.stamp, self.len, &self.ids, msgs, s)
    }
    pub fn set_stamp(&mut self, stamp: Option<WireStamp>) {
        if stamp.is_some() && !self.ids.is_empty() {
            self.ids = Vec::new();
        }
        self.stamp = stamp;
    }
    pub fn truncate(&mut self, at: usize) {
        let k = self.non_zero.partition_point(|&(m, _)| m < at);
        self.total -= self.non_zero[k..]
            .iter()
            .map(|&(_, c)| c as usize)
            .sum::<usize>();
        self.sizes.truncate(self.total);
        self.ids.truncate(at);
        self.len = self.len.min(at);
        self.non_zero.truncate(k);
    }
    fn record(&mut self, id: Option<u64>, n: usize) {
        if self.stamp.is_none() {
            self.ids.push(pack_id(id));
        }
        if n > 0 {
            self.non_zero
                .push((self.len, u32::try_from(n).unwrap_or(u32::MAX)));
            self.total += n;
        }
        self.len += 1;
    }
    pub fn push(&mut self, id: Option<u64>, count: usize) {
        self.record(id, count);
        if count > 0 {
            self.sizes.resize(self.sizes.len() + count, 0);
        }
    }
    pub fn push_sizes(&mut self, id: Option<u64>, sizes: &[usize]) {
        self.record(id, sizes.len());
        if !sizes.is_empty() {
            self.sizes.extend_from_slice(sizes);
        }
    }
    pub fn sizes(&self) -> &[usize] {
        &self.sizes
    }
    pub fn stamp(&self) -> Option<WireStamp> {
        self.stamp
    }
    pub fn last_non_zero(&self) -> usize {
        self.non_zero.last().map_or(0, |&(_, c)| c as usize)
    }
    pub fn holder(&self, skipped: usize) -> Option<usize> {
        let mut seen = 0;
        self.non_zero.iter().find_map(|&(m, c)| {
            seen += c as usize;
            (seen > skipped).then_some(m)
        })
    }
    pub fn count_at(&self, idx: usize) -> usize {
        self.non_zero
            .binary_search_by_key(&idx, |&(m, _)| m)
            .map_or(0, |at| self.non_zero[at].1 as usize)
    }
    pub fn total(&self) -> usize {
        self.total
    }
}

#[derive(Default)]
pub struct WireCache {
    tools: Atom<Option<Arc<Encoded<Vec<ClaudeToolSpec>>>>>,
    system: Atom<Option<Arc<Encoded<Arc<Value>>>>>,
    hashed: Slot<Hashed>,
    seed: Slot<(Arc<[u8]>, bool)>,
    planted: Slot<SectionBytes>,
    layouts: Slot<Layouts>,
    planning: OnceLock<Option<Arc<dyn RecordSource>>>,
    chunk_store: OnceLock<Arc<dyn WireChunkStore>>,
    body: Slot<CachedBody>,
    images: Slot<ImageCache>,
}
impl fmt::Debug for WireCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireCache").finish_non_exhaustive()
    }
}
impl WireCache {
    #[doc(hidden)]
    pub fn plan_bodies(&self, source: Option<Arc<dyn RecordSource>>) {
        assert!(self.planning.set(source).is_ok());
        assert!(self.plans());
    }
    pub fn set_chunk_store(&self, store: Arc<dyn WireChunkStore>) {
        let _ = self.chunk_store.set(store);
    }
    pub(crate) fn chunk_store(&self) -> Option<&Arc<dyn WireChunkStore>> {
        self.chunk_store.get()
    }
    pub fn fresh_empty(&self) -> Self {
        let f = Self::default();
        if let Some(s) = self.planning.get() {
            f.plan_bodies(s.clone());
        }
        if let Some(s) = self.chunk_store.get() {
            f.set_chunk_store(Arc::clone(s));
        }
        f
    }
    pub(crate) fn plans(&self) -> bool {
        self.planning.get().is_some()
    }
    pub(crate) fn record_source(&self) -> Option<Arc<dyn RecordSource>> {
        self.planning.get().cloned().flatten()
    }
    pub fn layout<M: WireMessage>(&self, msgs: &[M]) -> MessageLayout {
        self.layout_stamped(msgs, None)
    }
    pub fn layout_stamped<M: WireMessage>(
        &self,
        msgs: &[M],
        stamp: Option<WireStamp>,
    ) -> MessageLayout {
        let mut l = self.layouts.take().unwrap_or_default();
        let known = known_prefix(l.stamp, l.len, &l.ids, msgs, stamp);
        l.ids.truncate(known);
        l.runs
            .truncate(l.runs.partition_point(|&(at, _)| at < known));
        l.len = l.len.min(known);
        let mut cur = l
            .runs
            .last()
            .map_or_else(MessageLayout::default, |&(_, v)| v);
        for (off, m) in msgs[known..].iter().enumerate() {
            cur = cur.then(m.layout());
            if stamp.is_none() {
                l.ids.push(pack_id(m.wire_id()));
            }
            if l.runs.last().is_none_or(|&(_, p)| p != cur) {
                l.runs.push((known + off, cur));
            }
            l.len += 1;
        }
        if stamp.is_some() && !l.ids.is_empty() {
            l.ids = Vec::new();
        }
        l.stamp = stamp;
        self.layouts.put(l);
        cur
    }
    pub fn plant_seed(&self, seed: Arc<[u8]>, verify: bool) {
        self.seed.put((seed, verify));
    }
    pub fn plant_wire_body(&self, body: SectionBytes) {
        self.planted.put(body);
    }
    pub fn harvest_wire_body(&self, cs: bool) -> Option<WireBodySection> {
        self.harvest_wire_body_within(cs, None)
    }
    pub fn harvest_wire_body_within(
        &self,
        cs: bool,
        budget: Option<u64>,
    ) -> Option<WireBodySection> {
        if budget == Some(0) {
            return None;
        }
        let seed = self.harvest_seed(cs)?;
        let mut body = self.body.take()?;
        let sec = body.wire_body(seed, budget);
        self.body.put(body);
        sec
    }
    pub fn harvest_seed(&self, cs: bool) -> Option<Vec<u8>> {
        let h = self.hashed.take()?;
        let s = h.seed(cs);
        self.hashed.put(h);
        s
    }
    pub(crate) fn planted_body_for_seed<M: WireMessage>(&self, msgs: &[M]) -> Option<CachedBody> {
        let bytes = self.planted.take()?;
        let (seed, verify) = self.seed.take()?;
        let body = if verify {
            CachedBody::planted(&bytes, &seed, msgs, self.chunk_store())
        } else {
            None
        };
        self.seed.put((seed, verify));
        body
    }
    pub(crate) fn seeded_hashed<M: WireMessage>(
        &self,
        msgs: &[M],
        encode: &dyn Fn(&crate::Message) -> Result<String, ClaudeError>,
    ) -> Result<Hashed, ClaudeError> {
        self.seeded_hashed_with_body(msgs, None, encode)
    }
    pub(crate) fn seeded_hashed_with_body<M: WireMessage>(
        &self,
        msgs: &[M],
        body: Option<&CachedBody>,
        encode: &dyn Fn(&crate::Message) -> Result<String, ClaudeError>,
    ) -> Result<Hashed, ClaudeError> {
        let prev = self.hashed.take().unwrap_or_default();
        let Some((seed, verify)) = self.seed.take() else {
            return Ok(prev);
        };
        if !prev.is_empty() {
            return Ok(prev);
        }
        Ok(Hashed::seeded(&seed, verify, msgs, body, encode)?.unwrap_or(prev))
    }
    pub(crate) fn keep_hashed(&self, h: Hashed) {
        self.hashed.put(h);
    }
    pub(crate) fn tools(
        &self,
        tools: &[ClaudeToolSpec],
    ) -> Result<Arc<Encoded<Vec<ClaudeToolSpec>>>, ClaudeError> {
        static LIVE: LazyLock<Entries<Vec<ClaudeToolSpec>>> = LazyLock::new(Atom::default);
        remembered(
            &self.tools,
            &LIVE,
            tools,
            |v| v.as_slice() == tools,
            || tools.to_vec(),
        )
    }
    pub(crate) fn system(&self, sys: &Arc<Value>) -> Result<Arc<Encoded<Arc<Value>>>, ClaudeError> {
        static LIVE: LazyLock<Entries<Arc<Value>>> = LazyLock::new(Atom::default);
        remembered(
            &self.system,
            &LIVE,
            &**sys,
            |v| Arc::ptr_eq(v, sys) || v == sys,
            || Arc::clone(sys),
        )
    }
    pub(crate) fn body(&self) -> Option<CachedBody> {
        self.body.take()
    }
    pub(crate) fn keep_body(&self, body: CachedBody) {
        self.body.put(body);
    }
    pub fn images_cache(&self) -> Option<ImageCache> {
        self.images.take()
    }
    pub fn keep_images(&self, cache: ImageCache) {
        self.images.put(cache);
    }
    pub fn tools_fingerprint(&self, tools: &[ClaudeToolSpec]) -> Result<String, ClaudeError> {
        Ok(self.tools(tools)?.fingerprint.clone())
    }
    pub fn system_fingerprint(&self, sys: Option<&Arc<Value>>) -> Result<String, ClaudeError> {
        match sys {
            Some(s) => Ok(self.system(s)?.fingerprint.clone()),
            None => Ok(crate::fingerprint(&None::<&Value>)),
        }
    }
}

fn remembered<T, Q: Serialize + ?Sized>(
    last: &Atom<Option<Arc<Encoded<T>>>>,
    live: &Entries<T>,
    value: &Q,
    equal: impl Fn(&T) -> bool,
    owned: impl FnOnce() -> T,
) -> Result<Arc<Encoded<T>>, ClaudeError> {
    if let Some(e) = last.read(|l| l.as_ref().filter(|e| equal(&e.value)).map(Arc::clone)) {
        return Ok(e);
    }
    let found = live.read(|es| {
        es.iter()
            .filter_map(Weak::upgrade)
            .find(|e| equal(&e.value))
    });
    let entry = match found {
        Some(e) => e,
        None => {
            let raw = serde_json::value::to_raw_value(value)?;
            let b = raw.get().as_bytes();
            let entry = Arc::new(Encoded {
                digest: nanocode_digest::blake3(b),
                fingerprint: crate::fingerprint_bytes(b),
                raw,
                value: owned(),
            });
            let weak = Arc::downgrade(&entry);
            live.update(|es| {
                es.retain(|e| e.strong_count() > 0);
                es.push(Weak::clone(&weak));
            });
            entry
        }
    };
    last.update(|l| *l = Some(Arc::clone(&entry)));
    Ok(entry)
}
