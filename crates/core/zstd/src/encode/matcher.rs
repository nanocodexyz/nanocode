use super::sequences::Sequence;

const HASH_MULTIPLIER: u64 = 0xCF1B_BCDC_B7A5_6463;
const HASH_READ_SIZE: usize = 8;
const REPEAT_OFFSETS_START: [u32; 3] = [1, 4, 8];
pub(crate) type SparseEntries = Vec<(u16, u16)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Strategy {
    Fast,
    DoubleFast,
    Lazy,
}

#[inline(always)]
fn read32(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

#[inline(always)]
fn read64(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

#[inline(always)]
const fn hash(word: u64, bytes: u32, log: u32) -> usize {
    ((word << (64 - 8 * bytes)).wrapping_mul(HASH_MULTIPLIER) >> (64 - log)) as usize
}

#[inline(always)]
fn common(data: &[u8], earlier: usize, current: usize, end: usize) -> usize {
    let (a, b) = (
        &data[earlier..earlier + (end - current)],
        &data[current..end],
    );
    let mut len = 0;
    let ((aw, ar), (bw, br)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    for (x, y) in aw.iter().zip(bw.iter()) {
        let diff = u64::from_le_bytes(*x) ^ u64::from_le_bytes(*y);
        if diff != 0 {
            return len + (diff.trailing_zeros() >> 3) as usize;
        }
        len += 8;
    }
    len + ar.iter().zip(br).take_while(|(x, y)| x == y).count()
}

#[inline(always)]
const fn reaches(dmax: usize, cand: usize, pos: usize) -> bool {
    cand < pos && pos - cand <= dmax
}

#[inline(always)]
fn repeat_at(dmax: usize, data: &[u8], pos: usize, offset: u32) -> bool {
    let off = offset as usize;
    off <= pos && off <= dmax && read32(data, pos - off) == read32(data, pos)
}

#[inline(always)]
const fn extend_backward(
    data: &[u8],
    anchor: usize,
    mut at: usize,
    mut earlier: usize,
    mut len: usize,
) -> (usize, usize, usize) {
    while at > anchor && earlier > 0 && data[at - 1] == data[earlier - 1] {
        at -= 1;
        earlier -= 1;
        len += 1;
    }
    (at, earlier, len)
}

pub(crate) struct Emitter {
    pub(crate) literals: Vec<u8>,
    pub(crate) sequences: Vec<Sequence>,
    pub(crate) repeats: [u32; 3],
}

impl Emitter {
    pub(crate) fn new(block_max: usize) -> Self {
        Self {
            literals: Vec::with_capacity(block_max),
            sequences: Vec::with_capacity((block_max / 16).max(64)),
            repeats: REPEAT_OFFSETS_START,
        }
    }

    #[inline(always)]
    fn emit(&mut self, data: &[u8], anchor: usize, start: usize, offset: usize, length: usize) {
        if anchor < start {
            self.literals.extend_from_slice(&data[anchor..start]);
        }
        let literal_length = (start - anchor) as u32;
        let offset_base = self.offset_base(offset as u32, literal_length == 0);
        self.sequences.push(Sequence {
            literal_length,
            match_length: length as u32,
            offset_base,
        });
    }

    const fn offset_base(&mut self, offset: u32, no_lits: bool) -> u32 {
        let [r1, r2, r3] = self.repeats;
        if !no_lits && offset == r1 {
            return 1;
        }
        if offset == r2 {
            self.repeats = [r2, r1, r3];
            return if no_lits { 1 } else { 2 };
        }
        if offset == r3 {
            self.repeats = [r3, r1, r2];
            return if no_lits { 2 } else { 3 };
        }
        if no_lits && r1 > 1 && offset == r1 - 1 {
            self.repeats = [offset, r1, r2];
            return 3;
        }
        self.repeats = [offset, r1, r2];
        offset + 3
    }
}

pub(crate) struct Matcher {
    strategy: Strategy,
    hash_log: u32,
    chain_log: u32,
    match_bytes: u32,
    long: Vec<u32>,
    short: Vec<u32>,
    distance_max: usize,
    base: u32,
}

impl Matcher {
    pub(crate) fn new(
        strategy: Strategy,
        hash_log: u32,
        chain_log: u32,
        match_min: u32,
        distance_max: usize,
        nonzero_base: bool,
    ) -> Self {
        Self {
            strategy,
            hash_log,
            chain_log,
            match_bytes: match_min.clamp(3, 7),
            long: vec![0; 1usize << hash_log],
            short: vec![
                0;
                if strategy == Strategy::Fast {
                    0
                } else {
                    1usize << chain_log
                }
            ],
            distance_max,
            base: u32::from(nonzero_base),
        }
    }

    pub(crate) fn apply_sparse(&mut self, long_e: &[(u16, u16)], short_e: &[(u16, u16)]) {
        let base = self.base;
        for (table, entries) in [(&mut self.long, long_e), (&mut self.short, short_e)] {
            if !entries.is_empty() {
                let mask = table.len() - 1;
                for &(slot, pos) in entries {
                    table[(slot as usize) & mask] = u32::from(pos).wrapping_add(base);
                }
            }
        }
    }

    pub(crate) fn collect_sparse(&self) -> (SparseEntries, SparseEntries) {
        let base = self.base;
        let collect = |t: &[u32]| {
            t.iter()
                .enumerate()
                .filter_map(|(s, &v)| (v >= base).then_some((s as u16, (v - base) as u16)))
                .collect()
        };
        (collect(&self.long), collect(&self.short))
    }

    pub(crate) fn prime_range(&mut self, data: &[u8], start: usize, end: usize) {
        let last = end.min(data.len().saturating_sub(HASH_READ_SIZE));
        if start >= last {
            return;
        }
        let (base, lm, sm) = (
            self.base,
            self.long.len() - 1,
            self.short.len().saturating_sub(1),
        );
        for pos in start..last {
            let word = read64(data, pos);
            let tagged = (pos as u32).wrapping_add(base);
            match self.strategy {
                Strategy::Fast => {
                    self.long[hash(word, self.match_bytes, self.hash_log) & lm] = tagged
                }
                Strategy::DoubleFast => {
                    self.long[hash(word, 8, self.hash_log) & lm] = tagged;
                    self.short[hash(word, self.match_bytes, self.chain_log) & sm] = tagged;
                }
                Strategy::Lazy => {
                    let slot = hash(word, self.match_bytes, self.hash_log) & lm;
                    self.short[pos & sm] = self.long[slot];
                    self.long[slot] = tagged;
                }
            }
        }
    }

    pub(crate) fn rebase(&mut self, shift: usize) {
        self.base = self.base.wrapping_add(u32::try_from(shift).unwrap());
    }

    pub(crate) fn block(&mut self, data: &[u8], start: usize, end: usize, emitter: &mut Emitter) {
        if end - start <= HASH_READ_SIZE + 1 {
            return emitter.literals.extend_from_slice(&data[start..end]);
        }
        match self.strategy {
            Strategy::Fast => self.greedy::<false>(data, start, end, emitter),
            Strategy::DoubleFast => self.greedy::<true>(data, start, end, emitter),
            Strategy::Lazy => self.lazy(data, start, end, emitter),
        }
    }

    fn greedy<const DOUBLE: bool>(
        &mut self,
        data: &[u8],
        start: usize,
        end: usize,
        emitter: &mut Emitter,
    ) {
        let (base, limit, dmax) = (self.base, end - HASH_READ_SIZE, self.distance_max);
        let (llog, slog, bytes) = (self.hash_log, self.chain_log, self.match_bytes);
        let lbytes = if DOUBLE { 8 } else { bytes };
        let (long, short) = (&mut self.long[..], &mut self.short[..]);
        let (lm, sm) = (long.len() - 1, short.len().saturating_sub(1));
        let tag = |p: usize| (p as u32).wrapping_add(base);
        let (mut pos, mut anchor) = (start, start);
        while pos < limit {
            let searched = pos;
            let word = read64(data, pos);
            let ls = hash(word, lbytes, llog) & lm;
            let lc = long[ls].wrapping_sub(base) as usize;
            long[ls] = tag(pos);
            let sc = if DOUBLE {
                let ss = hash(word, bytes, slog) & sm;
                let c = short[ss].wrapping_sub(base) as usize;
                short[ss] = tag(pos);
                c
            } else {
                0
            };
            let first = emitter.repeats[0];
            let found = if repeat_at(dmax, data, pos + 1, first) {
                let (at, e) = (pos + 1, pos + 1 - first as usize);
                Some((at, e, 4 + common(data, e + 4, at + 4, end)))
            } else if DOUBLE && reaches(dmax, lc, pos) && read64(data, lc) == word {
                Some((pos, lc, 8 + common(data, lc + 8, pos + 8, end)))
            } else if DOUBLE && reaches(dmax, sc, pos) && read32(data, sc) == word as u32 {
                let nw = read64(data, pos + 1);
                let ns = hash(nw, 8, llog) & lm;
                let nc = long[ns].wrapping_sub(base) as usize;
                long[ns] = tag(pos + 1);
                if reaches(dmax, nc, pos + 1) && read64(data, nc) == nw {
                    Some((pos + 1, nc, 8 + common(data, nc + 8, pos + 9, end)))
                } else {
                    Some((pos, sc, 4 + common(data, sc + 4, pos + 4, end)))
                }
            } else if !DOUBLE && reaches(dmax, lc, pos) && read32(data, lc) == word as u32 {
                Some((pos, lc, 4 + common(data, lc + 4, pos + 4, end)))
            } else {
                None
            };
            let Some((at, earlier, len)) = found else {
                pos += ((pos - anchor) >> 8) + 1;
                continue;
            };
            let (at, earlier, len) = extend_backward(data, anchor, at, earlier, len);
            emitter.emit(data, anchor, at, at - earlier, len);
            pos = at + len;
            anchor = pos;
            if pos <= limit {
                let w = read64(data, searched + 2);
                long[hash(w, lbytes, llog) & lm] = tag(searched + 2);
                long[hash(read64(data, pos - 2), lbytes, llog) & lm] = tag(pos - 2);
                if DOUBLE {
                    short[hash(w, bytes, slog) & sm] = tag(searched + 2);
                    short[hash(read64(data, pos - 1), bytes, slog) & sm] = tag(pos - 1);
                }
                while pos <= limit && repeat_at(dmax, data, pos, emitter.repeats[1]) {
                    let off = emitter.repeats[1] as usize;
                    let len = 4 + common(data, pos - off + 4, pos + 4, end);
                    let w = read64(data, pos);
                    long[hash(w, lbytes, llog) & lm] = tag(pos);
                    if DOUBLE {
                        short[hash(w, bytes, slog) & sm] = tag(pos);
                    }
                    emitter.emit(data, anchor, pos, off, len);
                    pos += len;
                    anchor = pos;
                }
            }
        }
        emitter.literals.extend_from_slice(&data[anchor..end]);
    }

    fn lazy(&mut self, data: &[u8], start: usize, end: usize, emitter: &mut Emitter) {
        let data = &data[..end];
        let limit = end.saturating_sub(HASH_READ_SIZE);
        let (hlog, bytes, dmax, base) = (
            self.hash_log,
            self.match_bytes,
            self.distance_max,
            self.base,
        );
        let (head, chain) = (&mut self.long[..], &mut self.short[..]);
        let (hm, cm) = (head.len() - 1, chain.len() - 1);
        let min_m = bytes as usize;
        let w_mask = if min_m == 3 { 0x00FF_FFFFu32 } else { u32::MAX };
        let find_best =
            |pos: usize, head: &mut [u32], chain: &mut [u32], reps: [u32; 3], no_lits: bool| {
                let (mut bl, mut bo) = (min_m - 1, 0usize);
                for rep in if no_lits {
                    [reps[1], reps[2], reps[0].saturating_sub(1)]
                } else {
                    reps
                } {
                    if rep > 0 && repeat_at(dmax, data, pos, rep) {
                        let len = 4 + common(data, pos - rep as usize + 4, pos + 4, end);
                        if len > bl {
                            (bl, bo) = (len, rep as usize);
                        }
                    }
                }
                let word = read64(data, pos);
                let slot = hash(word, bytes, hlog) & hm;
                let mut cand_raw = head[slot];
                chain[pos & cm] = cand_raw;
                head[slot] = (pos as u32).wrapping_add(base);
                let (w32, mut prev) = ((word as u32) & w_mask, pos);
                for _ in 0..8 {
                    let cand = cand_raw.wrapping_sub(base) as usize;
                    if cand >= prev || !reaches(dmax, cand, pos) {
                        break;
                    }
                    let off = pos - cand;
                    let probe = bl - usize::from(off < bo);
                    let ok = bo == 0 || pos + bl >= end || data[cand + probe] == data[pos + probe];
                    if ok && (read32(data, cand) & w_mask) == w32 {
                        let len = min_m + common(data, cand + min_m, pos + min_m, end);
                        if len > bl || (len == bl && (bo == 0 || off < bo)) {
                            (bl, bo) = (len, off);
                            if pos + bl >= end {
                                break;
                            }
                        }
                    }
                    if pos - cand > cm {
                        break;
                    }
                    prev = cand;
                    cand_raw = chain[cand & cm];
                }
                if bo == 0 || (bl == 3 && bo > 4096) {
                    (0, 0)
                } else {
                    (bl, bo)
                }
            };
        let (mut anchor, mut pos, mut next_ins) = (start, start, start);
        while pos <= limit {
            while next_ins < pos {
                let s = hash(read64(data, next_ins), bytes, hlog) & hm;
                chain[next_ins & cm] = head[s];
                head[s] = (next_ins as u32).wrapping_add(base);
                next_ins += 1;
            }
            let (mut len, mut off) = find_best(pos, head, chain, emitter.repeats, pos == anchor);
            next_ins = pos + 1;
            if len == 0 {
                pos += 1;
                continue;
            }
            let mut mpos = pos;
            while mpos < limit && len < 16 {
                let (l2, o2) = find_best(mpos + 1, head, chain, emitter.repeats, false);
                next_ins = mpos + 2;
                if l2 >= len + 2 || (l2 == len + 1 && o2 < off) {
                    (mpos, len, off) = (mpos + 1, l2, o2);
                } else {
                    break;
                }
            }
            let (mpos, earlier, len) = extend_backward(data, anchor, mpos, mpos - off, len);
            emitter.emit(data, anchor, mpos, mpos - earlier, len);
            pos = mpos + len;
            anchor = pos;
        }
        emitter.literals.extend_from_slice(&data[anchor..end]);
    }
}
