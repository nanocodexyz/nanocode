use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use nanocode_durability_core::{FoldError, SectionSource};

use super::{Cold, ColdGate, Gates, LiveContext, LiveError, Segment, SegmentMeta, Tally};
use crate::content::{At, ContentIndex, DigestMap, DigestSet, HashBuildHasher};
use crate::dictionary::{self, Level};
use crate::sections::Region;
use crate::sim::{Mutation, mutated};
use crate::store::{ChunkKey, Head};
use crate::wire::{
    ClientId, Entry, HASH_BYTES, Hash, ID_BYTES, Kind, Outcome, WireError, kept_gates_each,
    put_var, read_var,
};

const STATE_VERSION: u8 = 2;
const COLD_VERSION: u8 = 2;
const INDEX_VERSION: u8 = 2;
const RUNS_VERSION: u8 = 3;
const COLD_HEAD: usize = 32;
const SEGMENT_RECORD: usize = 24;
const INDEX_HEAD: usize = 24;
const WHOLE_RECORD: usize = HASH_BYTES + 2;
const KEY_RECORD: usize = HASH_BYTES + 2;
const RUN_RECORD: usize = 20;
const RUN_FANOUT: usize = 8;
const RUN_BASE: u32 = 64;

#[derive(Default)]
pub(super) struct RawKinds([AtomicU64; 3]);

impl Clone for RawKinds {
    fn clone(&self) -> Self {
        Self(std::array::from_fn(|k| {
            AtomicU64::new(self.0[k].load(Ordering::Relaxed))
        }))
    }
}

impl std::fmt::Debug for RawKinds {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("RawKinds").finish_non_exhaustive()
    }
}

fn raw_slot(kind: u8) -> Option<usize> {
    (crate::sections::GATELOG_COLD..=crate::sections::FOLD_COLD)
        .contains(&kind)
        .then(|| usize::from(kind - crate::sections::GATELOG_COLD))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct IndexRun {
    last: u64,
    records: u32,
}

#[derive(Default)]
pub(super) struct IndexRuns(nanocode_sync::Atom<Vec<IndexRun>>);

impl Clone for IndexRuns {
    fn clone(&self) -> Self {
        Self(nanocode_sync::Atom::new(self.0.get().as_ref().clone()))
    }
}

impl std::fmt::Debug for IndexRuns {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("IndexRuns")
            .field(&self.0.get())
            .finish()
    }
}

const fn run_level(records: u32) -> u32 {
    let (mut level, mut size) = (0, RUN_BASE);
    while records > size {
        level += 1;
        size = size.saturating_mul(RUN_FANOUT as u32);
    }
    level
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveSections {
    pub state: Vec<u8>,
    pub cold: Vec<u8>,
    pub index: Vec<u8>,
}

#[derive(Clone)]
enum ColdFrameSource {
    Inline(Arc<[u8]>),
    External {
        blob: Arc<nanocode_sync::ExternalBlob>,
        start: usize,
        len: usize,
    },
    Paged {
        section: nanocode_sync::SectionBytes,
        start: usize,
        len: usize,
    },
}

pub struct LiveColdSource {
    front: Vec<u8>,
    segments: Vec<ColdFrameSource>,
    ids: Vec<u8>,
    total_len: u64,
    regions: Vec<Region>,
}

impl LiveColdSource {
    #[must_use]
    pub fn cold_regions(&self) -> Vec<Region> {
        self.regions.clone()
    }

    #[must_use]
    pub fn to_vec(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(usize::try_from(self.total_len).unwrap_or(0));
        let _ = self.write_section(&mut |chunk| {
            out.extend_from_slice(chunk);
            Ok(())
        });
        out
    }
}

impl SectionSource for LiveColdSource {
    fn section_len(&self) -> u64 {
        self.total_len
    }

    fn regions(&self) -> Vec<(u64, Option<u64>)> {
        self.regions
            .iter()
            .map(|r| (r.start as u64, r.cut.map(|c| c as u64)))
            .collect()
    }

    fn write_section(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError> {
        if !self.front.is_empty() {
            write(&self.front)?;
        }
        let mut scratch = Vec::new();
        for seg in &self.segments {
            match seg {
                ColdFrameSource::Inline(bytes) if !bytes.is_empty() => write(bytes)?,
                ColdFrameSource::External { blob, start, len } if *len > 0 => {
                    scratch.resize(*len, 0);
                    if !blob.read_at(*start, &mut scratch) {
                        return Err(FoldError::Encode(
                            "external cold segment frame unreadable".to_owned(),
                        ));
                    }
                    write(&scratch)?;
                }
                ColdFrameSource::Paged {
                    section,
                    start,
                    len,
                } if *len > 0 => {
                    let bytes = section.read(*start..*start + *len).ok_or_else(|| {
                        FoldError::Encode("paged cold segment frame unreadable".to_owned())
                    })?;
                    write(&bytes)?;
                }
                _ => {}
            }
        }
        if !self.ids.is_empty() {
            write(&self.ids)?;
        }
        Ok(())
    }
}

pub struct StreamingLiveSections {
    pub state: Vec<u8>,
    pub cold: Arc<LiveColdSource>,
    pub index: Vec<u8>,
}

impl Default for StreamingLiveSections {
    fn default() -> Self {
        Self {
            state: Vec::new(),
            cold: Arc::new(LiveColdSource {
                front: Vec::new(),
                segments: Vec::new(),
                ids: Vec::new(),
                total_len: 0,
                regions: Vec::new(),
            }),
            index: Vec::new(),
        }
    }
}

impl StreamingLiveSections {
    #[must_use]
    pub fn cold_regions(&self) -> Vec<Region> {
        self.cold.cold_regions()
    }

    #[must_use]
    pub fn index_regions(&self) -> Vec<Region> {
        index_regions_of(&self.index)
    }
}

fn u32_at(bytes: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize)
}

fn u64_at(bytes: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?)).ok()
}

fn index_regions_of(index: &[u8]) -> Vec<Region> {
    let front = (|| {
        if index.first() != Some(&RUNS_VERSION) {
            return None;
        }
        let front = INDEX_HEAD
            .checked_add(u32_at(index, 4)?.checked_mul(ID_BYTES)?)?
            .checked_add(u32_at(index, 8)?.checked_mul(HASH_BYTES)?)?
            .checked_add(u32_at(index, 12)?.checked_mul(RUN_RECORD)?)?;
        (front <= index.len()).then_some(front)
    })();
    front
        .map(|start| vec![Region { start, cut: None }])
        .unwrap_or_default()
}

fn build_cold_regions(
    segments: usize,
    gates_at: usize,
    frames_at: usize,
    ids_at: usize,
    frame_cut: Option<usize>,
    ids_cut: Option<usize>,
) -> Vec<Region> {
    let last = segments.checked_sub(1);
    vec![
        Region {
            start: COLD_HEAD,
            cut: last.map(|i| COLD_HEAD + i * SEGMENT_RECORD),
        },
        Region {
            start: gates_at,
            cut: None,
        },
        Region {
            start: frames_at,
            cut: frame_cut,
        },
        Region {
            start: ids_at,
            cut: ids_cut,
        },
    ]
}

impl LiveSections {
    #[must_use]
    pub fn cold_regions(&self) -> Vec<Region> {
        self.regions().unwrap_or_default()
    }

    #[must_use]
    pub fn index_regions(&self) -> Vec<Region> {
        index_regions_of(&self.index)
    }

    fn regions(&self) -> Option<Vec<Region>> {
        let cold = &self.cold;
        let segments = u32_at(cold, 8)?;
        let frames = u64_at(cold, 16)?;
        let table = u64_at(cold, 24)?;
        let gates_at = COLD_HEAD.checked_add(segments.checked_mul(SEGMENT_RECORD)?)?;
        let frames_at = gates_at.checked_add(table)?;
        let ids_at = frames_at.checked_add(frames)?;
        if ids_at > cold.len() {
            return None;
        }
        let last = segments.checked_sub(1);
        let record = |i: usize| COLD_HEAD + i * SEGMENT_RECORD;
        let frame_cut = match last {
            Some(last) => Some(frames_at.checked_add(u64_at(cold, record(last))?)?),
            None => None,
        };
        let ids_cut = match last {
            Some(last) => {
                let mut held = 0_usize;
                for i in 0..last {
                    held = held.checked_add(u32_at(cold, record(i) + 16)?)?;
                }
                Some(ids_at.checked_add(held.checked_mul(ID_BYTES)?)?)
            }
            None => None,
        };
        Some(build_cold_regions(
            segments, gates_at, frames_at, ids_at, frame_cut, ids_cut,
        ))
    }
}

struct Fixed<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Fixed<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], WireError> {
        let end = self.at.checked_add(len).ok_or(WireError::Truncated)?;
        let taken = self.bytes.get(self.at..end).ok_or(WireError::Truncated)?;
        self.at = end;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let mut array = [0; N];
        array.copy_from_slice(self.take(N)?);
        Ok(array)
    }

    fn u8(&mut self) -> Result<u8, WireError> {
        Ok(self.array::<1>()?[0])
    }

    fn u32(&mut self) -> Result<u32, WireError> {
        self.array().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Result<u64, WireError> {
        self.array().map(u64::from_le_bytes)
    }

    fn usize_u64(&mut self) -> Result<usize, WireError> {
        usize::try_from(self.u64()?).map_err(|_| WireError::Truncated)
    }

    fn var(&mut self) -> Result<u64, WireError> {
        read_var("live varint", || self.u8())
    }

    fn signed(&mut self) -> Result<i64, WireError> {
        let zigzag = self.var()?;
        Ok((zigzag >> 1) as i64 ^ -((zigzag & 1) as i64))
    }

    fn count(&mut self, each: usize) -> Result<usize, WireError> {
        let count = self.u32()? as usize;
        if count.saturating_mul(each) > self.rest() {
            return Err(WireError::Truncated);
        }
        Ok(count)
    }

    fn flag(&mut self) -> Result<bool, WireError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            byte => Err(WireError::Tag {
                what: "live state flag",
                byte,
            }),
        }
    }

    fn opt<T>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, WireError>,
    ) -> Result<Option<T>, WireError> {
        if self.flag()? {
            Ok(Some(read(self)?))
        } else {
            Ok(None)
        }
    }

    fn text(&mut self) -> Result<String, WireError> {
        let len = self.u32()? as usize;
        String::from_utf8(self.take(len)?.to_vec()).map_err(|_| WireError::Utf8)
    }

    fn names(&mut self) -> Result<Vec<String>, WireError> {
        let count = self.count(4)?;
        (0..count).map(|_| self.text()).collect()
    }

    const fn rest(&self) -> usize {
        self.bytes.len() - self.at
    }

    const fn end(&self) -> Result<(), WireError> {
        match self.rest() {
            0 => Ok(()),
            rest => Err(WireError::Trailing(rest)),
        }
    }
}

fn put_u32(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(
        &u32::try_from(value)
            .expect("a live snapshot count fits u32")
            .to_le_bytes(),
    );
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_opt<T>(out: &mut Vec<u8>, value: Option<T>, write: impl FnOnce(&mut Vec<u8>, T)) {
    match value {
        None => out.push(0),
        Some(v) => {
            out.push(1);
            write(out, v);
        }
    }
}

fn put_names(out: &mut Vec<u8>, names: &[String]) {
    put_u32(out, names.len());
    for name in names {
        put_u32(out, name.len());
        out.extend_from_slice(name.as_bytes());
    }
}

fn put_delta(out: &mut Vec<u8>, value: i64) {
    put_var(out, ((value << 1) ^ (value >> 63)) as u64);
}

fn put_runs(out: &mut Vec<u8>, runs: &[(usize, u64)], below: usize) {
    let kept: Vec<_> = runs.iter().filter(|(at, _)| *at < below).collect();
    put_u32(out, kept.len());
    let (mut last_at, mut last_value) = (0_usize, 0_u64);
    for (at, value) in kept {
        put_var(out, (*at - last_at) as u64);
        put_delta(out, value.wrapping_sub(last_value) as i64);
        (last_at, last_value) = (*at, *value);
    }
}

fn read_runs(fixed: &mut Fixed<'_>, below: usize) -> Result<Vec<(usize, u64)>, WireError> {
    let count = fixed.count(2)?;
    let mut runs: Vec<(usize, u64)> = Vec::with_capacity(count);
    let (mut last_at, mut last_value) = (0_usize, 0_u64);
    for _ in 0..count {
        let step = usize::try_from(fixed.var()?).map_err(|_| WireError::Truncated)?;
        let at = last_at.checked_add(step).ok_or(WireError::Truncated)?;
        let value = last_value.wrapping_add(fixed.signed()? as u64);
        (last_at, last_value) = (at, value);
        let first = runs.is_empty();
        if (first && at != 0)
            || (!first && runs.last().is_some_and(|(last, _)| *last >= at))
            || at >= below
        {
            return Err(WireError::Tag {
                what: "live gate run",
                byte: 0,
            });
        }
        runs.push((at, value));
    }
    if below > 0 && runs.is_empty() {
        return Err(WireError::Truncated);
    }
    Ok(runs)
}

fn read_whole_entries(
    fixed: &mut Fixed<'_>,
    hashes: Vec<Hash>,
    bounds: Option<(u64, u64)>,
    wholes: &mut DigestMap<At>,
) -> Result<(), WireError> {
    for hash in hashes {
        let at = At {
            seq: fixed.var()?,
            entry: fixed.var()?,
        };
        let dup = wholes.insert(hash, at).is_some();
        if let Some((floor, last)) = bounds
            && (!(at.seq > floor && at.seq <= last) || dup)
        {
            return Err(WireError::Tag {
                what: "live index run records in its gates",
                byte: 0,
            });
        }
    }
    Ok(())
}

fn read_key_entries(
    fixed: &mut Fixed<'_>,
    key_hashes: Vec<Hash>,
    bounds: Option<(u64, u64)>,
    hashes: &mut DigestSet,
    placed: &mut DigestMap<ChunkKey>,
) -> Result<(), WireError> {
    for hash in key_hashes {
        let seq = fixed.var()?;
        let ord = u32::try_from(fixed.var()?).map_err(|_| WireError::Tag {
            what: "live chunk key ord",
            byte: 0,
        })?;
        let dup = placed.insert(hash, ChunkKey { seq, ord, hash }).is_some();
        if let Some((floor, last)) = bounds
            && (!(seq > floor && seq <= last) || dup)
        {
            return Err(WireError::Tag {
                what: "live index run records in its gates",
                byte: 0,
            });
        }
        if !mutated(Mutation::SnapshotChunkKeysUnindexed) {
            hashes.insert(hash);
        }
    }
    Ok(())
}

fn sorted_hashes(
    fixed: &mut Fixed<'_>,
    count: usize,
    what: &'static str,
) -> Result<Vec<Hash>, WireError> {
    let mut hashes: Vec<Hash> = Vec::with_capacity(count.min(fixed.rest() / HASH_BYTES));
    for _ in 0..count {
        let hash = fixed.array::<HASH_BYTES>()?;
        if hashes.last().is_some_and(|last| *last >= hash) {
            return Err(WireError::Tag { what, byte: 0 });
        }
        hashes.push(hash);
    }
    Ok(hashes)
}

impl LiveContext {
    #[must_use]
    pub fn stays_raw(&self, kind: u8, len: usize) -> bool {
        let Some(slot) = raw_slot(kind) else {
            return false;
        };
        match self.raw.0[slot].load(Ordering::Relaxed) {
            0 => false,
            stored => {
                let last = stored - 1;
                len as u64 <= last + last / 16
            }
        }
    }

    pub fn stored_section(&self, kind: u8, raw: Option<usize>) {
        if let Some(slot) = raw_slot(kind) {
            self.raw.0[slot].store(raw.map_or(0, |len| len as u64 + 1), Ordering::Relaxed);
        }
    }

    #[must_use]
    pub fn sections(&self) -> Option<LiveSections> {
        let streaming = self.sections_streaming()?;
        Some(LiveSections {
            state: streaming.state,
            cold: streaming.cold.to_vec(),
            index: streaming.index,
        })
    }

    #[must_use]
    pub fn sections_streaming(&self) -> Option<StreamingLiveSections> {
        if !self.kept_fits() {
            return None;
        }
        let cold_gates = self.cold.gate_count();
        let mut state = Vec::with_capacity(256);
        state.push(STATE_VERSION);
        let tally = &self.tally;
        put_u64(&mut state, tally.turn_entries as u64);
        put_u64(&mut state, tally.summaries as u64);
        put_opt(&mut state, tally.last_close, |s, (at, outcome)| {
            put_u64(s, at as u64);
            s.push(outcome.byte());
        });
        put_u32(&mut state, tally.templates.len());
        for template in &tally.templates {
            state.extend_from_slice(template);
        }
        put_u32(&mut state, tally.logged.len());
        for logged in &tally.logged {
            put_names(&mut state, logged);
        }
        state.push(u8::from(tally.unordered));
        put_u64(&mut state, tally.tool_bound);
        put_opt(&mut state, self.template.as_ref(), |s, t| {
            s.extend_from_slice(t)
        });
        put_opt(&mut state, self.tools.as_deref(), put_names);
        put_u64(&mut state, self.resident as u64);
        put_u64(&mut state, self.stored);
        let gates = &self.gates;
        put_u64(&mut state, gates.first);
        put_u32(&mut state, cold_gates);
        gates.kinds.write_bytes(cold_gates, &mut state);
        put_runs(&mut state, &gates.epochs, cold_gates);
        put_runs(&mut state, &gates.turns.to_runs(cold_gates), cold_gates);
        let compressed: Vec<_> = gates
            .compressed
            .iter()
            .filter(|(at, _)| *at < cold_gates)
            .collect();
        put_u32(&mut state, compressed.len());
        for (at, value) in compressed {
            put_u32(&mut state, *at);
            state.push(u8::from(value.is_some()));
            put_u64(&mut state, value.unwrap_or(0));
        }
        put_opt(
            &mut state,
            gates
                .compaction
                .filter(|seq| *seq < gates.first + cold_gates as u64),
            put_u64,
        );
        put_u64(&mut state, self.cold.entries as u64);
        put_u64(&mut state, self.cold.bytes as u64);
        let mut kept = Vec::new();
        let _ = self.write_kept_from(cold_gates, &mut kept, &mut |_| {
            Ok::<(), std::convert::Infallible>(())
        });
        put_u64(&mut state, kept.len() as u64);
        state.extend_from_slice(&kept);
        let (cold, mut held) = self.cold.section_source();
        for live in &self.entries {
            match &live.entry {
                Entry::Input { id, .. } => {
                    held.insert(*id);
                }
                Entry::Seen(ids) => held.extend(ids.iter().map(|(_, id)| *id)),
                _ => {}
            }
        }
        let index = self.index_section(&held);
        if crate::sim::sections_verified() {
            self.restores_lookups(&LiveSections {
                state: state.clone(),
                cold: cold.to_vec(),
                index: index.clone(),
            });
        }
        Some(StreamingLiveSections {
            state,
            cold: Arc::new(cold),
            index,
        })
    }

    fn planned_runs(&self, whole: &[(Hash, At)], keys: &[ChunkKey]) -> Vec<IndexRun> {
        let seqs = || {
            whole
                .iter()
                .map(|(_, at)| at.seq)
                .chain(keys.iter().map(|k| k.seq))
        };
        let last = seqs().max().unwrap_or(0).max(self.head.last);
        let mut runs = self.runs.0.get().as_ref().clone();
        if runs.last().is_some_and(|run| run.last > last) {
            runs.clear();
        }
        let bound = runs.last().map_or(0, |run| run.last);
        let fresh = seqs().filter(|seq| *seq > bound).count();
        if fresh > 0 {
            runs.push(IndexRun {
                last,
                records: u32::try_from(fresh).unwrap_or(u32::MAX),
            });
        }
        while runs.len() >= RUN_FANOUT {
            let tail = &runs[runs.len() - RUN_FANOUT..];
            let level = run_level(tail[0].records);
            if !tail.iter().all(|run| run_level(run.records) == level) {
                break;
            }
            let merged = IndexRun {
                last: tail[RUN_FANOUT - 1].last,
                records: tail.iter().fold(0_u32, |s, r| s.saturating_add(r.records)),
            };
            runs.truncate(runs.len() - RUN_FANOUT);
            runs.push(merged);
        }
        self.runs.0.set(runs.clone());
        runs
    }

    fn index_runs(
        &self,
        seen: &[ClientId],
        whole: &[(Hash, At)],
        chunks: &[Hash],
        keys: &[ChunkKey],
    ) -> Vec<u8> {
        let runs = self.planned_runs(whole, keys);
        let bounds: Vec<u64> = runs.iter().map(|r| r.last).collect();
        let place = |seq: u64| bounds.partition_point(|last| *last < seq);
        let mut wholes = vec![Vec::new(); runs.len()];
        for record in whole {
            wholes[place(record.1.seq)].push(record);
        }
        let mut placed = vec![Vec::new(); runs.len()];
        for key in keys {
            placed[place(key.seq)].push(key);
        }
        let bodies: Vec<Vec<u8>> = wholes
            .iter()
            .zip(&placed)
            .map(|(ws, ks)| {
                let mut body = Vec::with_capacity(ws.len() * WHOLE_RECORD + ks.len() * KEY_RECORD);
                for (hash, _) in ws {
                    body.extend_from_slice(hash);
                }
                for key in ks {
                    body.extend_from_slice(&key.hash);
                }
                for (_, at) in ws {
                    put_var(&mut body, at.seq);
                    put_var(&mut body, at.entry);
                }
                for key in ks {
                    put_var(&mut body, key.seq);
                    put_var(&mut body, u64::from(key.ord));
                }
                body
            })
            .collect();
        let front = INDEX_HEAD
            + seen.len() * ID_BYTES
            + chunks.len() * HASH_BYTES
            + runs.len() * RUN_RECORD;
        let mut out = Vec::with_capacity(front + bodies.iter().map(Vec::len).sum::<usize>());
        out.extend_from_slice(&[RUNS_VERSION, 0, 0, 0]);
        for n in [seen.len(), chunks.len(), runs.len(), 0, 0] {
            put_u32(&mut out, n);
        }
        for id in seen {
            out.extend_from_slice(id);
        }
        for hash in chunks {
            out.extend_from_slice(hash);
        }
        for ((run, body), (ws, ks)) in runs.iter().zip(&bodies).zip(wholes.iter().zip(&placed)) {
            put_u32(&mut out, ws.len());
            put_u32(&mut out, ks.len());
            put_u32(&mut out, body.len());
            put_u64(&mut out, run.last);
        }
        for body in &bodies {
            out.extend_from_slice(body);
        }
        out
    }

    fn restores_lookups(&self, sections: &LiveSections) {
        let mut probe = Self::new(self.head);
        if probe.restore_index(&sections.index).is_ok() {
            assert!(
                probe.chunks.keys().all(|hash| probe.index.has_chunk(hash)),
                "gates_snapshot_chunk_keys_unindexed: a sectioned snapshot's index restores a placed chunk it does not index"
            );
        }
        if let Ok(restored) =
            Self::from_sections(self.head, &sections.state, &sections.cold, &sections.index)
        {
            assert!(
                restored.seen == self.seen,
                "gates_snapshot_lifted_ids_unseen: a sectioned snapshot restores other seen client ids than it wrote"
            );
            assert!(
                restored.chunks == self.chunks
                    && restored.index.chunks_sorted(|_| true) == self.index.chunks_sorted(|_| true)
                    && restored.index.whole_sorted() == self.index.whole_sorted(),
                "gates_snapshot_chunk_keys_unindexed: a sectioned snapshot restores another content index than it wrote"
            );
            fn run_tail(index: &[u8]) -> Option<&[u8]> {
                index_regions_of(index).first().map(|r| &index[r.start..])
            }
            if let Some(written) = run_tail(&sections.index) {
                let rewritten = restored.index_section(&HashSet::new());
                assert!(
                    run_tail(&rewritten) == Some(written),
                    "gates_snapshot_index_runs_unstable: a restored context writes its index runs with other bytes than it read"
                );
            }
        }
    }

    fn index_section(&self, held: &HashSet<ClientId>) -> Vec<u8> {
        let seen = self.seen.filtered_sorted(held);
        let whole = self.index.whole_sorted();
        let chunks = self
            .index
            .chunks_sorted(|hash| !self.chunks.contains_key(hash));
        let mut keys: Vec<ChunkKey> = self.chunks.values().copied().collect();
        nanocode_sync::sort::sort_unstable_by(&mut keys, |a, b| a.hash.cmp(&b.hash));
        self.index_runs(&seen, &whole, &chunks, &keys)
    }

    pub fn from_sections(
        head: Head,
        state: &[u8],
        cold: &[u8],
        index: &[u8],
    ) -> Result<Self, LiveError> {
        let cold = nanocode_sync::SectionBytes::Whole(Arc::from(cold));
        Self::from_sections_paged(head, state, &cold, index)
    }

    pub fn from_sections_paged(
        head: Head,
        state: &[u8],
        cold: &nanocode_sync::SectionBytes,
        index: &[u8],
    ) -> Result<Self, LiveError> {
        let cold_first = cold.read(0..1.min(cold.len()));
        for (section, bytes, reads) in [
            ("live state", state, STATE_VERSION),
            (
                "live cold",
                cold_first.as_deref().unwrap_or(&[]),
                COLD_VERSION,
            ),
            ("live index", index, RUNS_VERSION),
        ] {
            if let Some(&found) = bytes.first()
                && !(found == INDEX_VERSION && reads == RUNS_VERSION)
                && found != reads
            {
                return Err(LiveError::Version {
                    section,
                    found,
                    reads,
                });
            }
        }
        let mut fixed = Fixed::new(state);
        if fixed.u8()? != STATE_VERSION {
            return Err(WireError::Tag {
                what: "live state version",
                byte: state[0],
            }
            .into());
        }
        let turn_entries = fixed.usize_u64()?;
        let summaries = fixed.usize_u64()?;
        let last_close = fixed.opt(|f| {
            let at = f.usize_u64()?;
            let byte = f.u8()?;
            let outcome = Outcome::from_byte(byte).ok_or(WireError::Tag {
                what: "live close outcome",
                byte,
            })?;
            Ok((at, outcome))
        })?;
        let count = fixed.count(HASH_BYTES)?;
        let templates = (0..count)
            .map(|_| fixed.array::<HASH_BYTES>())
            .collect::<Result<Vec<Hash>, _>>()?;
        let count = fixed.count(4)?;
        let logged = (0..count)
            .map(|_| fixed.names())
            .collect::<Result<Vec<_>, _>>()?;
        let tally = Tally {
            turn_entries,
            summaries,
            last_close,
            templates,
            logged,
            unordered: fixed.flag()?,
            tool_bound: fixed.u64()?,
        };
        let template = fixed.opt(|f| f.array::<HASH_BYTES>())?;
        let tools = fixed.opt(Fixed::names)?;
        let resident = fixed.usize_u64()?;
        let stored = fixed.u64()?;
        let first = fixed.u64()?;
        let cold_gates = fixed.count(1)?;
        let kinds = super::GateKinds::from_vec(
            fixed
                .take(cold_gates)?
                .iter()
                .map(|&byte| {
                    Kind::from_byte(byte).ok_or(WireError::Tag {
                        what: "live gate kind",
                        byte,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
        );
        let epochs = read_runs(&mut fixed, cold_gates)?;
        let turns = super::GateTurns::from_runs(read_runs(&mut fixed, cold_gates)?);
        let count = fixed.count(13)?;
        let mut compressed: Vec<(usize, Option<u64>)> = Vec::with_capacity(count);
        for _ in 0..count {
            let at = fixed.u32()? as usize;
            let some = fixed.flag()?;
            let value = fixed.u64()?;
            let ordered = compressed.last().map_or(at == 0, |(last, _)| *last < at);
            if !ordered || at >= cold_gates {
                return Err(WireError::Tag {
                    what: "live gate codec run",
                    byte: 0,
                }
                .into());
            }
            compressed.push((at, some.then_some(value)));
        }
        if cold_gates > 0 && compressed.is_empty() {
            return Err(WireError::Truncated.into());
        }
        let compaction = fixed.opt(Fixed::u64)?;
        let cold_entries = fixed.usize_u64()?;
        let cold_bytes = fixed.usize_u64()?;
        let kept_len = fixed.usize_u64()?;
        let kept = fixed.take(kept_len)?;
        fixed.end()?;

        let mut live = Self::new(head);
        live.gates = Gates {
            first: if cold_gates == 0 { 0 } else { first },
            kinds,
            epochs,
            turns,
            compressed,
            compaction,
        };
        live.cold = Cold::from_section_bytes(cold, cold_gates, cold_entries, cold_bytes)?;
        live.restore_index(index)?;
        live.tally = tally.clone();
        let indexed = kept_gates_each(kept, |decoded| live.apply(decoded))?;
        live.tally = tally;
        live.template = template;
        live.tools = tools;
        live.resident = resident;
        live.stored = stored;
        live.kept_from(head, indexed)
    }

    fn read_seen_ids(
        &self,
        fixed: &mut Fixed<'_>,
        count: usize,
    ) -> Result<Vec<ClientId>, WireError> {
        let mut ids = Vec::with_capacity(count + 64);
        if !mutated(Mutation::SnapshotLiftedIdsUnseen) {
            self.cold.for_each_sealed_id(|id| ids.push(id));
        }
        let mut last: Option<ClientId> = None;
        for _ in 0..count {
            let id = fixed.array::<ID_BYTES>()?;
            if last.is_some_and(|prev| prev >= id) {
                return Err(WireError::Tag {
                    what: "live seen ids in order",
                    byte: 0,
                });
            }
            last = Some(id);
            ids.push(id);
        }
        Ok(ids)
    }

    fn restore_runs(&mut self, index: &[u8]) -> Result<(), WireError> {
        let mut fixed = Fixed::new(index);
        let _ = fixed.array::<4>()?;
        let (seen, unplaced, runs) = (
            fixed.u32()? as usize,
            fixed.u32()? as usize,
            fixed.u32()? as usize,
        );
        let _ = (fixed.u32()?, fixed.u32()?);
        let front = seen
            .saturating_mul(ID_BYTES)
            .saturating_add(unplaced.saturating_mul(HASH_BYTES))
            .saturating_add(runs.saturating_mul(RUN_RECORD));
        if front > fixed.rest() {
            return Err(WireError::Length {
                declared: front as u64,
                actual: fixed.rest() as u64,
            });
        }
        let ids = self.read_seen_ids(&mut fixed, seen)?;
        let unplaced = sorted_hashes(&mut fixed, unplaced, "live chunk hashes in order")?;
        let mut directory: Vec<(usize, usize, usize, u64)> = Vec::with_capacity(runs);
        for _ in 0..runs {
            let row = (
                fixed.u32()? as usize,
                fixed.u32()? as usize,
                fixed.u32()? as usize,
                fixed.u64()?,
            );
            if directory.last().is_some_and(|prev| prev.3 >= row.3) {
                return Err(WireError::Tag {
                    what: "live index runs in gate order",
                    byte: 0,
                });
            }
            directory.push(row);
        }
        let total_whole: usize = directory.iter().map(|r| r.0).sum();
        let total_keys: usize = directory.iter().map(|r| r.1).sum();
        let mut wholes = HashMap::with_capacity_and_hasher(total_whole, HashBuildHasher);
        let mut hashes =
            HashSet::with_capacity_and_hasher(unplaced.len() + total_keys, HashBuildHasher);
        hashes.extend(unplaced);
        let mut placed = HashMap::with_capacity_and_hasher(total_keys, HashBuildHasher);
        let mut kept = Vec::with_capacity(runs);
        let mut floor = 0_u64;
        for (whole, keys, bytes, last) in directory {
            let mut run = Fixed::new(fixed.take(bytes)?);
            let whole_hashes = sorted_hashes(&mut run, whole, "live whole contents in order")?;
            let key_hashes = sorted_hashes(&mut run, keys, "live chunk keys in order")?;
            read_whole_entries(&mut run, whole_hashes, Some((floor, last)), &mut wholes)?;
            read_key_entries(
                &mut run,
                key_hashes,
                Some((floor, last)),
                &mut hashes,
                &mut placed,
            )?;
            run.end()?;
            kept.push(IndexRun {
                last,
                records: u32::try_from(whole + keys).unwrap_or(u32::MAX),
            });
            floor = last;
        }
        fixed.end()?;
        self.finish_restore_index(ids, wholes, hashes, placed);
        self.runs.0.set(kept);
        Ok(())
    }

    fn restore_index(&mut self, index: &[u8]) -> Result<(), WireError> {
        if index.first() == Some(&RUNS_VERSION) {
            return self.restore_runs(index);
        }
        let mut fixed = Fixed::new(index);
        let [version, _, _, _] = fixed.array::<4>()?;
        if version != INDEX_VERSION {
            return Err(WireError::Tag {
                what: "live index version",
                byte: version,
            });
        }
        let (seen, whole, chunks, keys) = (
            fixed.u32()? as usize,
            fixed.u32()? as usize,
            fixed.u32()? as usize,
            fixed.u32()? as usize,
        );
        let _ = fixed.u32()?;
        let wanted = seen
            .saturating_mul(ID_BYTES)
            .saturating_add(whole.saturating_mul(WHOLE_RECORD))
            .saturating_add(chunks.saturating_mul(HASH_BYTES))
            .saturating_add(keys.saturating_mul(KEY_RECORD));
        if wanted > fixed.rest() {
            return Err(WireError::Length {
                declared: wanted as u64,
                actual: fixed.rest() as u64,
            });
        }
        let ids = self.read_seen_ids(&mut fixed, seen)?;
        let whole_hashes = sorted_hashes(&mut fixed, whole, "live whole contents in order")?;
        let mut wholes = HashMap::with_capacity_and_hasher(whole, HashBuildHasher);
        read_whole_entries(&mut fixed, whole_hashes, None, &mut wholes)?;
        let unplaced = sorted_hashes(&mut fixed, chunks, "live chunk hashes in order")?;
        let key_hashes = sorted_hashes(&mut fixed, keys, "live chunk keys in order")?;
        let mut hashes = HashSet::with_capacity_and_hasher(chunks + keys, HashBuildHasher);
        hashes.extend(unplaced);
        let mut placed = HashMap::with_capacity_and_hasher(keys, HashBuildHasher);
        read_key_entries(&mut fixed, key_hashes, None, &mut hashes, &mut placed)?;
        fixed.end()?;
        self.finish_restore_index(ids, wholes, hashes, placed);
        Ok(())
    }

    fn finish_restore_index(
        &mut self,
        ids: Vec<ClientId>,
        wholes: DigestMap<At>,
        hashes: DigestSet,
        placed: DigestMap<ChunkKey>,
    ) {
        self.seen = super::SeenSet::from_unsorted(ids);
        self.index = ContentIndex::restored(wholes, hashes);
        self.chunks = placed;
    }
}

fn push_gate_table(out: &mut Vec<u8>, previous: &mut Option<ColdGate>, gates: &[ColdGate]) {
    for gate in gates {
        let (first, segment, expected) = match *previous {
            None => (0, 0, 0),
            Some(before) if before.segment == gate.segment => {
                (before.first, before.segment, before.end)
            }
            Some(before) => (before.first, before.segment, 0),
        };
        put_delta(out, i64::from(gate.first) - i64::from(first));
        put_delta(out, i64::from(gate.segment) - i64::from(segment));
        put_delta(out, i64::from(gate.start) - i64::from(expected));
        put_delta(out, i64::from(gate.end) - i64::from(gate.start));
        put_var(out, gate.inline);
        *previous = Some(*gate);
    }
}

fn read_gates(fixed: &mut Fixed<'_>, gates: usize) -> Result<Vec<ColdGate>, WireError> {
    let word = |base: u32, delta: i64| {
        u32::try_from(i64::from(base) + delta).map_err(|_| WireError::Tag {
            what: "live cold gate word",
            byte: 0,
        })
    };
    let mut out: Vec<ColdGate> = Vec::with_capacity(gates.min(fixed.rest()));
    for _ in 0..gates {
        let prev = out.last();
        let first = word(prev.map_or(0, |b| b.first), fixed.signed()?)?;
        let segment = word(prev.map_or(0, |b| b.segment), fixed.signed()?)?;
        let expected = prev.filter(|b| b.segment == segment).map_or(0, |b| b.end);
        let start = word(expected, fixed.signed()?)?;
        let end = word(start, fixed.signed()?)?;
        let inline = fixed.var()?;
        out.push(ColdGate {
            first,
            segment,
            start,
            end,
            inline,
        });
    }
    fixed.end()?;
    Ok(out)
}

fn inline_segment(frame: &[u8], plain: usize, seg_ids: &[ClientId], open_cap: usize) -> Segment {
    match plain {
        0 => {
            let mut open = Vec::with_capacity(open_cap.max(frame.len()));
            open.extend_from_slice(frame);
            Segment::Open(open)
        }
        plain => Segment::Sealed {
            frame: frame.into(),
            plain,
            ids: seg_ids.into(),
        },
    }
}

impl Cold {
    fn for_each_gates(&self, mut visit: impl FnMut(&[ColdGate])) {
        let mut buf = Vec::new();
        for segment in &self.segments {
            let (blob, off, count) = match segment {
                Segment::External { blob, meta } => (blob, 0, meta.gate_count as usize),
                Segment::Paged { gates, meta, .. } => (
                    gates,
                    meta.first_gate as usize * super::EXTERNAL_COLD_GATE_BYTES,
                    meta.gate_count as usize,
                ),
                _ => continue,
            };
            buf.resize(count * super::EXTERNAL_COLD_GATE_BYTES, 0);
            assert!(
                blob.read_at(off, &mut buf),
                "external cold segment gates are readable"
            );
            visit(&super::unpack_external_gates(&buf, count));
        }
        visit(&self.gates);
    }

    fn section_source(&self) -> (LiveColdSource, HashSet<ClientId>) {
        let open_tail: Option<(Vec<u8>, usize, Vec<ClientId>)> = match self.segments.last() {
            Some(Segment::Open(bytes)) if !bytes.is_empty() => {
                let mut lifted = bytes.clone();
                let ids = super::lift_ids(&mut lifted);
                dictionary::compress(&lifted, super::SEGMENT_DICTIONARY, Level::MIN)
                    .ok()
                    .filter(|frame| frame.len() < bytes.len() - bytes.len() / 8)
                    .map(|frame| (frame, bytes.len(), ids))
            }
            _ => None,
        };
        let total_gates = self.gate_count();
        let last_idx = self.segments.len().saturating_sub(1);
        let mut table = Vec::with_capacity(total_gates * 8);
        let mut previous = None;
        self.for_each_gates(|gates| push_gate_table(&mut table, &mut previous, gates));

        let mut seg_sources = Vec::with_capacity(self.segments.len());
        let mut ids_out = Vec::new();
        let mut held = HashSet::new();
        let mut id_buf = Vec::new();
        let mut front =
            Vec::with_capacity(COLD_HEAD + self.segments.len() * SEGMENT_RECORD + table.len());
        front.extend_from_slice(&[COLD_VERSION, 0, 0, 0]);
        front.extend_from_slice(
            &u32::try_from(super::SEGMENT_DICTIONARY.id())
                .expect("a dictionary id fits u32")
                .to_le_bytes(),
        );
        put_u32(&mut front, self.segments.len());
        put_u32(&mut front, total_gates);
        let frames_pos = front.len();
        put_u64(&mut front, 0);
        put_u64(&mut front, table.len() as u64);

        let mut at = 0_u64;
        let mut last_frame_at = 0_usize;
        let mut last_ids_before = 0_usize;
        for (idx, segment) in self.segments.iter().enumerate() {
            let (len, plain, ids_len) = match segment {
                Segment::Sealed { frame, plain, ids } => {
                    seg_sources.push(ColdFrameSource::Inline(Arc::from(frame.as_ref())));
                    for id in ids.iter() {
                        ids_out.extend_from_slice(id);
                        held.insert(*id);
                    }
                    (frame.len(), *plain, ids.len())
                }
                Segment::External { blob, meta } => {
                    let id_start = meta.gate_count as usize * super::EXTERNAL_COLD_GATE_BYTES;
                    let id_bytes = meta.id_count as usize * ID_BYTES;
                    if meta.id_count > 0 {
                        id_buf.resize(id_bytes, 0);
                        assert!(
                            blob.read_at(id_start, &mut id_buf),
                            "an external cold segment's ids are readable"
                        );
                        ids_out.extend_from_slice(&id_buf);
                        held.extend(id_buf.as_chunks::<ID_BYTES>().0.iter().copied());
                    }
                    seg_sources.push(ColdFrameSource::External {
                        blob: Arc::clone(blob),
                        start: id_start + id_bytes,
                        len: meta.frame_len as usize,
                    });
                    (
                        meta.frame_len as usize,
                        if meta.compressed { meta.plain } else { 0 },
                        meta.id_count as usize,
                    )
                }
                Segment::Paged {
                    section,
                    frame_at,
                    ids_at,
                    meta,
                    ..
                } => {
                    if meta.id_count > 0 {
                        let raw = section
                            .read(*ids_at..*ids_at + meta.id_count as usize * ID_BYTES)
                            .expect("a paged cold segment's ids are readable");
                        ids_out.extend_from_slice(&raw);
                        held.extend(raw.as_chunks::<ID_BYTES>().0.iter().copied());
                    }
                    seg_sources.push(ColdFrameSource::Paged {
                        section: section.clone(),
                        start: *frame_at,
                        len: meta.frame_len as usize,
                    });
                    (
                        meta.frame_len as usize,
                        if meta.compressed { meta.plain } else { 0 },
                        meta.id_count as usize,
                    )
                }
                Segment::Open(bytes) => {
                    if idx == last_idx
                        && let Some((frame, plain, ids)) = &open_tail
                    {
                        seg_sources.push(ColdFrameSource::Inline(Arc::from(frame.as_slice())));
                        for id in ids {
                            ids_out.extend_from_slice(id);
                            held.insert(*id);
                        }
                        (frame.len(), *plain, ids.len())
                    } else {
                        seg_sources.push(ColdFrameSource::Inline(Arc::from(bytes.as_slice())));
                        (bytes.len(), 0, 0)
                    }
                }
            };
            if idx == last_idx {
                last_frame_at = at as usize;
            } else {
                last_ids_before += ids_len;
            }
            put_u64(&mut front, at);
            put_u32(&mut front, len);
            put_u32(&mut front, plain);
            put_u32(&mut front, ids_len);
            put_u32(&mut front, 0);
            at += len as u64;
        }
        let frames = at as usize;
        front[frames_pos..frames_pos + 8].copy_from_slice(&at.to_le_bytes());
        front.extend_from_slice(&table);

        let gates_at = COLD_HEAD + self.segments.len() * SEGMENT_RECORD;
        let frames_at = gates_at + table.len();
        let ids_at = frames_at + frames;
        let last = self.segments.len().checked_sub(1);
        let regions = build_cold_regions(
            self.segments.len(),
            gates_at,
            frames_at,
            ids_at,
            last.map(|_| frames_at + last_frame_at),
            last.map(|_| ids_at + last_ids_before * ID_BYTES),
        );
        let source = LiveColdSource {
            total_len: (front.len() + frames + ids_out.len()) as u64,
            front,
            segments: seg_sources,
            ids: ids_out,
            regions,
        };
        if crate::sim::sections_verified() {
            self.refuses_stale(&source.to_vec(), table.len());
        }
        (source, held)
    }

    fn refuses_stale(&self, section: &[u8], table: usize) {
        let mut gates = Vec::with_capacity(self.gate_count());
        self.for_each_gates(|slice| gates.extend_from_slice(slice));
        let Some(gate) = gates
            .windows(2)
            .position(|pair| pair[0].segment == pair[1].segment && pair[1].end > pair[1].start)
        else {
            return;
        };
        gates[gate].end = gates[gate + 1].end;
        let mut stale_table = Vec::with_capacity(gates.len() * 8);
        let mut previous = None;
        push_gate_table(&mut stale_table, &mut previous, &gates);
        let base = COLD_HEAD + self.segments.len() * SEGMENT_RECORD;
        let mut stale = section[..base].to_vec();
        stale[24..32].copy_from_slice(&(stale_table.len() as u64).to_le_bytes());
        stale.extend_from_slice(&stale_table);
        stale.extend_from_slice(&section[base + table..]);
        let whole = nanocode_sync::SectionBytes::Whole(Arc::from(stale.as_slice()));
        assert!(
            Self::from_section_bytes(&whole, gates.len(), self.entries, self.bytes).is_err(),
            "gates_snapshot_cold_unchecked: a sectioned snapshot's cold gate that runs over the next gate's bytes restores"
        );
    }

    fn from_section_bytes(
        section: &nanocode_sync::SectionBytes,
        gates: usize,
        entries: usize,
        bytes: usize,
    ) -> Result<Self, WireError> {
        let head_bytes = section
            .read(0..COLD_HEAD.min(section.len()))
            .ok_or(WireError::Truncated)?;
        let mut fixed = Fixed::new(&head_bytes);
        let [version, _, _, _] = fixed.array::<4>()?;
        if version != COLD_VERSION {
            return Err(WireError::Tag {
                what: "live cold version",
                byte: version,
            });
        }
        let dictionary = u64::from(fixed.u32()?);
        if dictionary != super::SEGMENT_DICTIONARY.id() {
            return Err(WireError::Dictionary(dictionary));
        }
        let segments = fixed.u32()? as usize;
        let records = fixed.u32()? as usize;
        let frames = fixed.usize_u64()?;
        let gate_bytes = fixed.usize_u64()?;
        let remaining_after_head = section.len().saturating_sub(COLD_HEAD);
        let wanted = segments
            .saturating_mul(SEGMENT_RECORD)
            .saturating_add(gate_bytes)
            .saturating_add(frames);
        if records != gates || wanted > remaining_after_head {
            return Err(WireError::Length {
                declared: wanted as u64,
                actual: remaining_after_head as u64,
            });
        }
        let front_len = COLD_HEAD
            .checked_add(
                segments
                    .checked_mul(SEGMENT_RECORD)
                    .ok_or(WireError::Truncated)?,
            )
            .and_then(|n| n.checked_add(gate_bytes))
            .ok_or(WireError::Truncated)?;
        let front_bytes = section
            .read(COLD_HEAD..front_len)
            .ok_or(WireError::Truncated)?;
        let mut fixed = Fixed::new(&front_bytes);
        let stale = |what: &'static str| WireError::Tag { what, byte: 0 };
        let mut table = Vec::with_capacity(segments);
        let (mut next, mut lifted) = (0_usize, 0_usize);
        for _ in 0..segments {
            let at = fixed.usize_u64()?;
            let (len, plain, ids, _reserved) = (
                fixed.u32()? as usize,
                fixed.u32()? as usize,
                fixed.u32()? as usize,
                fixed.u32()?,
            );
            if at != next || at.saturating_add(len) > frames || (plain == 0 && ids != 0) {
                return Err(stale("live cold segments in order"));
            }
            next = at + len;
            table.push((at, len, plain, lifted, ids));
            lifted = lifted.saturating_add(ids);
        }
        if next != frames {
            return Err(stale("live cold segments filling their frames"));
        }
        let frames_at = front_len;
        let ids_at = frames_at.checked_add(frames).ok_or(WireError::Truncated)?;
        let total_expected = ids_at
            .checked_add(lifted.checked_mul(ID_BYTES).ok_or(WireError::Truncated)?)
            .ok_or(WireError::Truncated)?;
        if total_expected != section.len() {
            return Err(WireError::Length {
                declared: total_expected.saturating_sub(COLD_HEAD) as u64,
                actual: remaining_after_head as u64,
            });
        }
        let mut cold_gates = read_gates(&mut Fixed::new(fixed.take(gate_bytes)?), gates)?;
        fixed.end()?;
        let plain_of =
            |row: (usize, usize, usize, usize, usize)| if row.2 == 0 { row.1 } else { row.2 };
        if !mutated(Mutation::SnapshotColdUnchecked) {
            let mut previous: Option<&ColdGate> = None;
            for gate in &cold_gates {
                let segment = gate.segment as usize;
                let Some(&row) = table.get(segment) else {
                    return Err(stale("live cold gate in a segment"));
                };
                let follows = match previous {
                    None => segment == 0 && gate.start == 0 && gate.first == 0,
                    Some(before) if before.segment == gate.segment => {
                        gate.start == before.end && gate.first >= before.first
                    }
                    Some(before) => {
                        segment == before.segment as usize + 1
                            && gate.start == 0
                            && before.end as usize == plain_of(table[before.segment as usize])
                            && gate.first >= before.first
                    }
                };
                if !follows || gate.end < gate.start || gate.end as usize > plain_of(row) {
                    return Err(stale("live cold gates tiling their segments"));
                }
                previous = Some(gate);
            }
            let filled = match previous {
                None => segments == 0,
                Some(last) => {
                    last.segment as usize + 1 == segments
                        && last.end as usize == plain_of(table[segments - 1])
                        && (last.first as usize) <= entries
                }
            };
            if !filled {
                return Err(stale("live cold gates filling their segments"));
            }
        }
        let last = table.len().saturating_sub(1);
        let can_externalize = nanocode_sync::external_store().is_some();
        let mut gate_cursor = 0usize;
        let mut paged_gate_count = 0usize;
        let mut seg_ranges = Vec::with_capacity(table.len());
        for (index, &(_, _, plain, _, _)) in table.iter().enumerate() {
            let seg_start = gate_cursor;
            while gate_cursor < cold_gates.len()
                && cold_gates[gate_cursor].segment as usize == index
            {
                gate_cursor += 1;
            }
            let keep_ext = index < last || (plain != 0 && !mutated(Mutation::ColdSealTakesAll));
            if keep_ext {
                paged_gate_count = gate_cursor;
            }
            seg_ranges.push((seg_start, gate_cursor, keep_ext));
        }

        let mut external_gates = 0usize;
        let mut built = Vec::with_capacity(table.len());
        let paged_blob = (section.whole().is_none() && can_externalize && paged_gate_count > 0)
            .then(|| {
                let mut packed =
                    Vec::with_capacity(paged_gate_count * super::EXTERNAL_COLD_GATE_BYTES);
                super::pack_cold_gates(&cold_gates[..paged_gate_count], &mut packed);
                nanocode_sync::external_put_uncompressed(&packed)
            })
            .flatten();

        if let Some(gates_blob) = paged_blob {
            for ((at, len, plain, from, count), (seg_start, seg_end, keep_paged)) in
                table.into_iter().zip(seg_ranges)
            {
                let compressed = plain != 0;
                if keep_paged {
                    built.push(Segment::Paged {
                        section: section.clone(),
                        gates: Arc::clone(&gates_blob),
                        frame_at: frames_at + at,
                        ids_at: ids_at + from * ID_BYTES,
                        meta: SegmentMeta::build(
                            seg_start,
                            &cold_gates[seg_start..seg_end],
                            if compressed { count } else { 0 },
                            len,
                            plain,
                            compressed,
                        ),
                    });
                    external_gates = seg_end;
                } else {
                    let frame = section
                        .read(frames_at + at..frames_at + at + len)
                        .ok_or(WireError::Truncated)?;
                    let ids_raw = compressed
                        .then(|| {
                            section
                                .read(ids_at + from * ID_BYTES..ids_at + (from + count) * ID_BYTES)
                                .ok_or(WireError::Truncated)
                        })
                        .transpose()?;
                    let seg_ids = ids_raw
                        .as_deref()
                        .map_or(&[][..], |raw| raw.as_chunks::<ID_BYTES>().0);
                    built.push(inline_segment(
                        &frame,
                        plain,
                        seg_ids,
                        super::segment_bytes(),
                    ));
                }
            }
        } else {
            let area = section
                .read(frames_at..ids_at)
                .ok_or(WireError::Truncated)?;
            let held = section
                .read(ids_at..total_expected)
                .ok_or(WireError::Truncated)?;
            for (index, ((at, len, plain, from, count), (seg_start, seg_end, keep_ext))) in
                table.into_iter().zip(seg_ranges).enumerate()
            {
                let frame = &area[at..at + len];
                let compressed = plain != 0;
                let seg_ids = if compressed {
                    held[from * ID_BYTES..(from + count) * ID_BYTES]
                        .as_chunks::<ID_BYTES>()
                        .0
                } else {
                    &[]
                };
                let seg_gates = &cold_gates[seg_start..seg_end];
                if keep_ext && can_externalize {
                    let packed = super::pack_external_segment(seg_gates, seg_ids, frame);
                    if let Some(blob) = nanocode_sync::external_put_uncompressed(&packed) {
                        built.push(Segment::External {
                            blob,
                            meta: SegmentMeta::build(
                                seg_start,
                                seg_gates,
                                seg_ids.len(),
                                frame.len(),
                                plain,
                                compressed,
                            ),
                        });
                        external_gates = seg_end;
                        continue;
                    }
                }
                let open_cap = if index == last {
                    super::segment_bytes()
                } else {
                    len
                };
                built.push(inline_segment(frame, plain, seg_ids, open_cap));
            }
        }

        let remaining_gates = if external_gates > 0 {
            cold_gates.split_off(external_gates)
        } else {
            cold_gates
        };
        Ok(Self {
            segments: built,
            gates: remaining_gates,
            external_gates,
            entries,
            bytes,
            last: super::LastRead::default(),
        })
    }
}
