use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fmt,
    ops::Range,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::Atom;

pub trait ExternalStore: Send + Sync {
    fn put(&self, id: u64, bytes: &[u8]) -> bool;

    fn put_uncompressed(&self, id: u64, bytes: &[u8]) -> bool {
        self.put(id, bytes)
    }

    fn get(&self, id: u64) -> Option<Vec<u8>>;

    fn read_at(&self, id: u64, at: usize, out: &mut [u8]) -> bool {
        self.get(id).is_some_and(|bytes| {
            let Some(slice) = at.checked_add(out.len()).and_then(|end| bytes.get(at..end)) else {
                return false;
            };
            out.copy_from_slice(slice);
            true
        })
    }

    fn drop_blob(&self, id: u64);
}

static EXTERNAL_STORE: OnceLock<Arc<dyn ExternalStore>> = OnceLock::new();
static NEXT_BLOB_ID: AtomicU64 = AtomicU64::new(1 << 40);

pub fn install_external_store(store: Arc<dyn ExternalStore>) {
    let _ = EXTERNAL_STORE.set(store);
}

#[must_use]
pub fn external_store() -> Option<&'static Arc<dyn ExternalStore>> {
    EXTERNAL_STORE.get()
}

pub struct ExternalBlob {
    id: u64,
    len: usize,
    store: Arc<dyn ExternalStore>,
}

impl ExternalBlob {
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
    pub fn read(&self) -> Option<Vec<u8>> {
        self.store.get(self.id)
    }

    #[must_use]
    pub fn read_at(&self, at: usize, out: &mut [u8]) -> bool {
        at.checked_add(out.len()).is_some_and(|end| end <= self.len)
            && self.store.read_at(self.id, at, out)
    }
}

impl fmt::Debug for ExternalBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalBlob")
            .field("id", &self.id)
            .field("len", &self.len)
            .finish()
    }
}

impl Drop for ExternalBlob {
    fn drop(&mut self) {
        self.store.drop_blob(self.id);
    }
}

fn put_raw(bytes: &[u8], compressed: bool) -> Option<ExternalBlob> {
    let store = EXTERNAL_STORE.get()?;
    let id = NEXT_BLOB_ID.fetch_add(1, Ordering::Relaxed);
    let ok = if compressed {
        store.put(id, bytes)
    } else {
        store.put_uncompressed(id, bytes)
    };
    ok.then(|| ExternalBlob {
        id,
        len: bytes.len(),
        store: Arc::clone(store),
    })
}

#[must_use]
pub fn external_put_raw(bytes: &[u8]) -> Option<ExternalBlob> {
    put_raw(bytes, true)
}

#[must_use]
pub fn external_put(bytes: &[u8]) -> Option<Arc<ExternalBlob>> {
    external_put_raw(bytes).map(Arc::new)
}

#[must_use]
pub fn external_put_uncompressed_raw(bytes: &[u8]) -> Option<ExternalBlob> {
    put_raw(bytes, false)
}

#[must_use]
pub fn external_put_uncompressed(bytes: &[u8]) -> Option<Arc<ExternalBlob>> {
    external_put_uncompressed_raw(bytes).map(Arc::new)
}

pub trait RowSource: Send + Sync {
    fn read(&self, key: &[u8], out: &mut [u8]) -> bool;

    fn read_many(
        &self,
        keys: &[&[u8]],
        lens: &[usize],
        sink: &mut (dyn FnMut(usize, Vec<u8>) + Send),
    ) -> bool {
        for (idx, (&key, &len)) in keys.iter().zip(lens.iter()).enumerate() {
            let mut buf = vec![0; len];
            if !self.read(key, &mut buf) {
                return false;
            }
            sink(idx, buf);
        }
        true
    }
}

enum Kept {
    Held(Arc<Vec<u8>>),
    External(ExternalBlob),
}

struct RowPart {
    rows: Arc<Rows>,
    key: Vec<u8>,
    len: usize,
    check: Option<RowCheck>,
    kept: OnceLock<Kept>,
}

pub type RowCheck = (u64, u64, fn(&[u8], u64) -> u64);

pub struct Rows {
    id: u64,
    source: Arc<dyn RowSource>,
    live: Atom<BTreeMap<Vec<u8>, Vec<Weak<RowPart>>>>,
}

const CACHE_BYTES: usize = 4 << 20;

#[derive(Clone)]
struct Cached {
    rows: u64,
    key: Vec<u8>,
    body: Arc<Vec<u8>>,
    verified: Option<(u64, u64)>,
}

static NEXT_ROWS: AtomicU64 = AtomicU64::new(1);
std::thread_local! {
    static ROW_PARTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
static ROW_LOADS: AtomicU64 = AtomicU64::new(0);
static SQL_ROWS: OnceLock<Arc<Rows>> = OnceLock::new();

fn row_cache() -> &'static Atom<VecDeque<Cached>> {
    static CACHE: OnceLock<Atom<VecDeque<Cached>>> = OnceLock::new();
    CACHE.get_or_init(|| Atom::new(VecDeque::new()))
}

pub fn install_row_source(source: Arc<dyn RowSource>) {
    let _ = SQL_ROWS.set(Rows::new(source));
}

#[must_use]
pub fn row_source() -> Option<&'static Arc<Rows>> {
    SQL_ROWS.get()
}

#[must_use]
pub fn row_parts() -> u64 {
    ROW_PARTS.get()
}

#[must_use]
pub fn row_loads() -> u64 {
    ROW_LOADS.load(Ordering::Relaxed)
}

fn check_ok(
    body: &[u8],
    len: usize,
    verified: Option<(u64, u64)>,
    check: Option<RowCheck>,
) -> bool {
    if body.len() != len {
        return false;
    }
    match check {
        Some((seed, expected, hash)) => {
            verified == Some((seed, expected)) || hash(body, seed) == expected
        }
        None => true,
    }
}

fn cached_checked(
    rows: u64,
    key: &[u8],
    len: usize,
    check: Option<RowCheck>,
) -> Option<Option<Arc<Vec<u8>>>> {
    let (body, verified) = row_cache().update(|cache| {
        let at = cache.iter().position(|e| e.rows == rows && e.key == key)?;
        let entry = cache.remove(at)?;
        let found = (Arc::clone(&entry.body), entry.verified);
        cache.push_back(entry);
        Some(found)
    })?;
    Some(check_ok(&body, len, verified, check).then_some(body))
}

fn cache_put(rows: u64, key: &[u8], body: &Arc<Vec<u8>>, verified: Option<(u64, u64)>) {
    row_cache().update(|cache| {
        cache.retain(|e| !(e.rows == rows && e.key == key));
        cache.push_back(Cached {
            rows,
            key: key.to_vec(),
            body: Arc::clone(body),
            verified,
        });
        let mut total: usize = cache.iter().map(|e| e.body.len()).sum();
        while total > CACHE_BYTES && cache.len() > 1 {
            if let Some(entry) = cache.pop_front() {
                total -= entry.body.len();
            }
        }
    });
}

fn forget_rows(mut drop_entry: impl FnMut(&Cached) -> bool) {
    row_cache().update(|cache| cache.retain(|e| !drop_entry(e)));
}

impl Rows {
    #[must_use]
    pub fn new(source: Arc<dyn RowSource>) -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_ROWS.fetch_add(1, Ordering::Relaxed),
            source,
            live: Atom::new(BTreeMap::new()),
        })
    }

    fn part_checked(
        self: &Arc<Self>,
        key: Vec<u8>,
        len: usize,
        check: Option<RowCheck>,
    ) -> Arc<RowPart> {
        let part = Arc::new(RowPart {
            rows: Arc::clone(self),
            key: key.clone(),
            len,
            check,
            kept: OnceLock::new(),
        });
        self.live.update(|live| {
            let parts = live.entry(key.clone()).or_default();
            parts.retain(|p| p.strong_count() > 0);
            parts.push(Arc::downgrade(&part));
        });
        ROW_PARTS.set(ROW_PARTS.get() + 1);
        part
    }

    pub fn retire(&self, key: &[u8]) {
        let parts = self.live.update(|live| live.remove(key));
        for part in parts.into_iter().flatten().filter_map(|p| p.upgrade()) {
            part.keep();
        }
        forget_rows(|e| e.rows == self.id && e.key == key);
    }

    pub fn retire_prefix(&self, prefix: &[u8]) {
        let keys: Vec<Vec<u8>> = self.live.read(|live| {
            live.range(prefix.to_vec()..)
                .take_while(|(key, _)| key.starts_with(prefix))
                .map(|(key, _)| key.clone())
                .collect()
        });
        for key in keys {
            self.retire(&key);
        }
        forget_rows(|e| e.rows == self.id && e.key.starts_with(prefix));
    }

    #[must_use]
    pub fn unretired(&self) -> Vec<Vec<u8>> {
        self.live.read(|live| {
            live.iter()
                .filter(|(_, parts)| {
                    parts
                        .iter()
                        .any(|p| p.upgrade().is_some_and(|p| p.kept.get().is_none()))
                })
                .map(|(key, _)| key.clone())
                .collect()
        })
    }

    fn load(&self, key: &[u8], len: usize, check: Option<RowCheck>) -> Option<Arc<Vec<u8>>> {
        if let Some(hit) = cached_checked(self.id, key, len, check) {
            return hit;
        }
        let mut body = vec![0; len];
        if !self.source.read(key, &mut body) || !check_ok(&body, len, None, check) {
            return None;
        }
        ROW_LOADS.fetch_add(1, Ordering::Relaxed);
        let body = Arc::new(body);
        cache_put(self.id, key, &body, check.map(|(s, e, _)| (s, e)));
        Some(body)
    }

    fn load_many(&self, reqs: &[(&[u8], usize, Option<RowCheck>)]) -> Vec<Option<Arc<Vec<u8>>>> {
        let mut out = vec![None; reqs.len()];
        let (mut miss_idx, mut miss_keys, mut miss_lens) = (Vec::new(), Vec::new(), Vec::new());
        for (idx, &(key, len, check)) in reqs.iter().enumerate() {
            if let Some(Some(body)) = cached_checked(self.id, key, len, check) {
                out[idx] = Some(body);
            } else {
                miss_idx.push(idx);
                miss_keys.push(key);
                miss_lens.push(len);
            }
        }
        if miss_idx.is_empty() {
            return out;
        }
        let mut fetched = vec![None; miss_idx.len()];
        if !self
            .source
            .read_many(&miss_keys, &miss_lens, &mut |at, buf| {
                if let Some(slot) = fetched.get_mut(at) {
                    *slot = Some(buf);
                }
            })
        {
            return out;
        }
        for (at, maybe) in fetched.into_iter().enumerate() {
            let Some(bytes) = maybe else {
                continue;
            };
            let idx = miss_idx[at];
            let (_, len, check) = reqs[idx];
            if check_ok(&bytes, len, None, check) {
                ROW_LOADS.fetch_add(1, Ordering::Relaxed);
                out[idx] = Some(Arc::new(bytes));
            }
        }
        out
    }
}

impl fmt::Debug for Rows {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rows").field("id", &self.id).finish()
    }
}

pub enum FrameSlice {
    Vec(Arc<Vec<u8>>, Range<usize>),
    Slice(Arc<[u8]>, Range<usize>),
    Owned(Vec<u8>),
}

impl FrameSlice {
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Vec(buf, range) => &buf[range.clone()],
            Self::Slice(buf, range) => &buf[range.clone()],
            Self::Owned(buf) => buf.as_slice(),
        }
    }
}

impl AsRef<[u8]> for FrameSlice {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl RowPart {
    fn keep(&self) {
        if self.kept.get().is_some() {
            return;
        }
        let Some(body) = self.rows.load(&self.key, self.len, self.check) else {
            return;
        };
        let kept = match external_put_uncompressed_raw(&body) {
            Some(blob) => Kept::External(blob),
            None => Kept::Held(body),
        };
        let _ = self.kept.set(kept);
    }

    fn read_at(&self, at: usize, out: &mut [u8]) -> bool {
        let Some(end) = at.checked_add(out.len()).filter(|end| *end <= self.len) else {
            return false;
        };
        match self.kept.get() {
            Some(Kept::Held(bytes)) => {
                out.copy_from_slice(&bytes[at..end]);
                true
            }
            Some(Kept::External(blob)) => blob.read_at(at, out),
            None => self
                .rows
                .load(&self.key, self.len, self.check)
                .is_some_and(|body| {
                    out.copy_from_slice(&body[at..end]);
                    true
                }),
        }
    }
}

impl Drop for RowPart {
    fn drop(&mut self) {
        let removed = self.rows.live.update(|live| {
            if let Some(parts) = live.get_mut(&self.key) {
                parts.retain(|p| p.strong_count() > 0);
                if parts.is_empty() {
                    live.remove(&self.key);
                    return true;
                }
            }
            false
        });
        if removed {
            forget_rows(|e| e.rows == self.rows.id && e.key == self.key);
        }
    }
}

enum Part {
    Held(Arc<[u8]>),
    External(ExternalBlob),
    Row(Arc<RowPart>),
}

pub struct Pages {
    len: usize,
    parts: Vec<(usize, usize, Part)>,
}

impl Pages {
    #[must_use]
    pub const fn new(len: usize) -> Self {
        Self {
            len,
            parts: Vec::new(),
        }
    }

    pub fn hold(&mut self, at: usize, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.parts
                .push((at, bytes.len(), Part::Held(Arc::from(bytes))));
        }
    }

    pub fn page(&mut self, at: usize, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let part = match external_put_uncompressed_raw(bytes) {
            Some(blob) => Part::External(blob),
            None => Part::Held(Arc::from(bytes)),
        };
        self.parts.push((at, bytes.len(), part));
    }

    pub fn row(&mut self, at: usize, len: usize, rows: &Arc<Rows>, key: Vec<u8>) {
        self.row_checked(at, len, rows, key, None);
    }

    pub fn row_checked(
        &mut self,
        at: usize,
        len: usize,
        rows: &Arc<Rows>,
        key: Vec<u8>,
        check: Option<RowCheck>,
    ) {
        if len > 0 {
            self.parts
                .push((at, len, Part::Row(rows.part_checked(key, len, check))));
        }
    }

    #[must_use]
    pub fn finished(mut self) -> Option<Self> {
        crate::sort::sort_unstable_by(&mut self.parts, |a, b| a.0.cmp(&b.0));
        let mut next = 0;
        for (at, len, _) in &self.parts {
            if *at != next {
                return None;
            }
            next = at.checked_add(*len)?;
        }
        (next == self.len).then_some(self)
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn each<E>(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), E>,
        missing: impl Fn() -> E,
    ) -> Result<(), E> {
        for (_, _, part) in &self.parts {
            match part {
                Part::Held(bytes) => write(bytes)?,
                Part::External(blob) => write(&blob.read().ok_or_else(&missing)?)?,
                Part::Row(row) => {
                    let mut bytes = vec![0; row.len];
                    if !row.read_at(0, &mut bytes) {
                        return Err(missing());
                    }
                    write(&bytes)?;
                }
            }
        }
        Ok(())
    }

    fn copy_range(
        &self,
        range: Range<usize>,
        loaded: Option<&HashMap<usize, Arc<Vec<u8>>>>,
    ) -> Option<Vec<u8>> {
        let mut out = vec![0; range.len()];
        let first = self
            .parts
            .partition_point(|(at, len, _)| at + len <= range.start);
        let mut filled = 0;
        for (offset, (at, len, part)) in self.parts[first..].iter().enumerate() {
            if *at >= range.end {
                break;
            }
            let from = range.start.max(*at) - at;
            let to = range.end.min(at + len) - at;
            let into = out.get_mut(filled..filled + (to - from))?;
            match part {
                Part::Held(bytes) => into.copy_from_slice(bytes.get(from..to)?),
                Part::External(blob) => {
                    if !blob.read_at(from, into) {
                        return None;
                    }
                }
                Part::Row(row) => {
                    if let Some(body) = loaded.and_then(|map| map.get(&(first + offset))) {
                        into.copy_from_slice(body.get(from..to)?);
                    } else if !row.read_at(from, into) {
                        return None;
                    }
                }
            }
            filled += to - from;
        }
        (filled == range.len()).then_some(out)
    }

    #[must_use]
    pub fn read(&self, range: Range<usize>) -> Option<Vec<u8>> {
        if range.start > range.end || range.end > self.len {
            return None;
        }
        self.copy_range(range, None)
    }

    #[must_use]
    pub fn read_ranges(&self, ranges: &[Range<usize>]) -> Option<Vec<FrameSlice>> {
        self.read_ranges_cached(ranges, &mut None)
    }

    #[must_use]
    pub fn read_ranges_cached(
        &self,
        ranges: &[Range<usize>],
        carry: &mut Option<(usize, Arc<Vec<u8>>)>,
    ) -> Option<Vec<FrameSlice>> {
        if ranges.is_empty() {
            return Some(Vec::new());
        }
        let carry_entry = carry.take();
        let carry_idx = carry_entry.as_ref().map(|(idx, _)| *idx);
        let (mut row_indices, mut seen, mut last_row) = (Vec::new(), HashSet::new(), None);
        for range in ranges {
            if range.start > range.end || range.end > self.len {
                return None;
            }
            if range.is_empty() {
                continue;
            }
            let first = self
                .parts
                .partition_point(|(at, len, _)| at + len <= range.start);
            for (offset, (at, _, part)) in self.parts[first..].iter().enumerate() {
                if *at >= range.end {
                    break;
                }
                let idx = first + offset;
                if let Part::Row(row) = part
                    && row.kept.get().is_none()
                {
                    last_row = Some(idx);
                    if carry_idx != Some(idx) && seen.insert(idx) {
                        row_indices.push(idx);
                    }
                }
            }
        }
        let mut loaded = HashMap::with_capacity(row_indices.len() + 1);
        if let Some((idx, body)) = carry_entry {
            loaded.insert(idx, body);
        }
        if !row_indices.is_empty() {
            let mut by_source: Vec<(Arc<Rows>, Vec<usize>)> = Vec::new();
            for idx in row_indices {
                let Part::Row(row) = &self.parts[idx].2 else {
                    continue;
                };
                if let Some(group) = by_source.iter_mut().find(|(r, _)| r.id == row.rows.id) {
                    group.1.push(idx);
                } else {
                    by_source.push((Arc::clone(&row.rows), vec![idx]));
                }
            }
            for (rows, group) in by_source {
                let reqs: Vec<_> = group
                    .iter()
                    .map(|&pi| match &self.parts[pi].2 {
                        Part::Row(row) => (row.key.as_slice(), row.len, row.check),
                        _ => unreachable!(),
                    })
                    .collect();
                for (pi, body) in group.into_iter().zip(rows.load_many(&reqs)) {
                    loaded.insert(pi, body?);
                }
            }
        }
        if let Some(last_idx) = last_row
            && let Some(body) = loaded.get(&last_idx)
        {
            *carry = Some((last_idx, Arc::clone(body)));
        }
        let mut out = Vec::with_capacity(ranges.len());
        for range in ranges {
            if range.is_empty() {
                out.push(FrameSlice::Owned(Vec::new()));
                continue;
            }
            let first = self
                .parts
                .partition_point(|(at, len, _)| at + len <= range.start);
            if let Some((at, len, part)) = self.parts.get(first)
                && range.start >= *at
                && range.end <= at + len
            {
                let sub = range.start - at..range.end - at;
                match part {
                    Part::Held(bytes) => {
                        out.push(FrameSlice::Slice(Arc::clone(bytes), sub));
                        continue;
                    }
                    Part::Row(_) if loaded.contains_key(&first) => {
                        out.push(FrameSlice::Vec(Arc::clone(&loaded[&first]), sub));
                        continue;
                    }
                    _ => {}
                }
            }
            out.push(FrameSlice::Owned(
                self.copy_range(range.clone(), Some(&loaded))?,
            ));
        }
        Some(out)
    }
}

impl fmt::Debug for Pages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pages")
            .field("len", &self.len)
            .field("parts", &self.parts.len())
            .finish()
    }
}

#[derive(Clone)]
pub enum SectionBytes {
    Whole(Arc<[u8]>),
    Paged(Arc<Pages>),
}

impl SectionBytes {
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Whole(bytes) => bytes.len(),
            Self::Paged(pages) => pages.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn read(&self, range: Range<usize>) -> Option<Cow<'_, [u8]>> {
        match self {
            Self::Whole(bytes) => bytes.get(range).map(Cow::Borrowed),
            Self::Paged(pages) => pages.read(range).map(Cow::Owned),
        }
    }

    #[must_use]
    pub fn read_ranges(&self, ranges: &[Range<usize>]) -> Option<Vec<FrameSlice>> {
        self.read_ranges_cached(ranges, &mut None)
    }

    #[must_use]
    pub fn read_ranges_cached(
        &self,
        ranges: &[Range<usize>],
        carry: &mut Option<(usize, Arc<Vec<u8>>)>,
    ) -> Option<Vec<FrameSlice>> {
        match self {
            Self::Whole(bytes) => ranges
                .iter()
                .map(|r| {
                    bytes
                        .get(r.clone())
                        .map(|_| FrameSlice::Slice(Arc::clone(bytes), r.clone()))
                })
                .collect(),
            Self::Paged(pages) => pages.read_ranges_cached(ranges, carry),
        }
    }

    #[must_use]
    pub const fn whole(&self) -> Option<&Arc<[u8]>> {
        match self {
            Self::Whole(bytes) => Some(bytes),
            Self::Paged(_) => None,
        }
    }
}

impl fmt::Debug for SectionBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Whole(bytes) => f.debug_tuple("Whole").field(&bytes.len()).finish(),
            Self::Paged(pages) => f.debug_tuple("Paged").field(&pages.len()).finish(),
        }
    }
}

impl From<Arc<[u8]>> for SectionBytes {
    fn from(bytes: Arc<[u8]>) -> Self {
        Self::Whole(bytes)
    }
}
