use alloc::vec::Vec;

use super::check::CRC32_TABLE;
use super::filter::FILTERS_MAX;
use super::lzma::DICT_SIZE_MIN;
use super::stream::{Action, Coder, Error, LzmaOptions, MatchFinder as MatchFinderId, Status};

pub(crate) const DICT_SIZE_MAX: u32 = (1 << 30) + (1 << 29);
const HASH_2_SIZE: u32 = 1 << 10;
const HASH_3_SIZE: u32 = 1 << 16;
const NEXT_FILTERS_BUFFERED_MAX: usize = 32 * (FILTERS_MAX - 1);

#[derive(Clone, Copy)]
pub(crate) struct Match {
    pub(crate) len: u32,
    pub(crate) dist: u32,
}

impl Match {
    pub(crate) const EMPTY: Self = Self { len: 0, dist: 0 };
}

pub(crate) const fn hash_bytes(kind: MatchFinderId) -> u32 {
    match kind {
        MatchFinderId::BinaryTree2 => 2,
        MatchFinderId::HashChain3 | MatchFinderId::BinaryTree3 => 3,
        MatchFinderId::HashChain4 | MatchFinderId::BinaryTree4 => 4,
    }
}

const fn is_bt(kind: MatchFinderId) -> bool {
    matches!(
        kind,
        MatchFinderId::BinaryTree2 | MatchFinderId::BinaryTree3 | MatchFinderId::BinaryTree4
    )
}

pub(crate) fn memcmplen(buffer: &[u8], first: usize, second: usize, len: u32, limit: u32) -> u32 {
    if len >= limit {
        return limit;
    }
    let end = limit as usize;
    let (left, right) = (&buffer[first..first + end], &buffer[second..second + end]);
    let mut i = len as usize;
    while i + 8 <= end {
        let a = u64::from_le_bytes(left[i..i + 8].try_into().expect("8"));
        let b = u64::from_le_bytes(right[i..i + 8].try_into().expect("8"));
        let diff = a ^ b;
        if diff != 0 {
            return (i + (diff.trailing_zeros() / 8) as usize) as u32;
        }
        i += 8;
    }
    while i < end && left[i] == right[i] {
        i += 1;
    }
    i as u32
}

pub(crate) const fn not_equal_16(buffer: &[u8], first: usize, second: usize) -> bool {
    buffer[first] != buffer[second] || buffer[first + 1] != buffer[second + 1]
}

fn reserve<T>(count: u32) -> Result<Vec<T>, Error> {
    let mut v = Vec::new();
    v.try_reserve_exact(count as usize)
        .map_err(|_| Error::Memory)?;
    Ok(v)
}

pub(crate) struct MatchFinder {
    buffer: Vec<u8>,
    size: u32,
    keep_before: u32,
    keep_after: u32,
    offset: u32,
    pub(crate) read_pos: u32,
    pub(crate) read_ahead: u32,
    pub(crate) read_limit: u32,
    pub(crate) write_pos: u32,
    pending: u32,
    kind: MatchFinderId,
    hash: Vec<u32>,
    son: Vec<u32>,
    sons_per_pos: usize,
    cyclic_pos: u32,
    cyclic_size: u32,
    hash_mask: u32,
    depth: u32,
    pub(crate) nice_len: u32,
    pub(crate) match_len_max: u32,
    pub(crate) action: Action,
}

impl MatchFinder {
    pub(crate) fn new(
        opts: &LzmaOptions,
        before_size: u32,
        after_size: u32,
        match_len_max: u32,
        nice_len: u32,
    ) -> Result<Self, Error> {
        if opts.dict_size < DICT_SIZE_MIN
            || opts.dict_size > DICT_SIZE_MAX
            || nice_len > match_len_max
        {
            return Err(Error::Options);
        }
        let keep_before = before_size + opts.dict_size;
        let keep_after = after_size + match_len_max;
        let mut extra = opts.dict_size / 2;
        if extra > (1 << 30) {
            extra /= 2;
        }
        let size = keep_before
            + extra
            + (before_size + match_len_max + after_size) / 2
            + (1 << 19)
            + keep_after;
        let cyclic_size = opts.dict_size + 1;
        let hb = hash_bytes(opts.match_finder);
        let bt = is_bt(opts.match_finder);
        let hash_mask = compute_hash_mask(hb, opts.dict_size);
        let hash_count = hash_mask
            + 1
            + if hb > 2 { HASH_2_SIZE } else { 0 }
            + if hb > 3 { HASH_3_SIZE } else { 0 };
        let sons_per_pos = if bt { 2 } else { 1 };
        let depth = match (opts.depth, bt) {
            (0, true) => 16 + nice_len / 2,
            (0, false) => 4 + nice_len / 4,
            (d, _) => d,
        };
        let buffer = reserve(size)?;
        let mut hash = reserve(hash_count)?;
        hash.resize(hash_count as usize, 0);
        let son = reserve(cyclic_size * sons_per_pos as u32)?;
        Ok(Self {
            buffer,
            size,
            keep_before,
            keep_after,
            offset: cyclic_size,
            read_pos: 0,
            read_ahead: 0,
            read_limit: 0,
            write_pos: 0,
            pending: 0,
            kind: opts.match_finder,
            hash,
            son,
            sons_per_pos,
            cyclic_pos: 0,
            cyclic_size,
            hash_mask,
            depth,
            nice_len,
            match_len_max,
            action: Action::Run,
        })
    }

    pub(crate) fn prime(&mut self, window: &[u8]) {
        let kept = &window[window.len().saturating_sub(self.cyclic_size as usize - 1)..];
        if kept.is_empty() {
            return;
        }
        self.buffer.extend_from_slice(kept);
        self.write_pos = kept.len() as u32;
        self.action = Action::SyncFlush;
        self.skip_positions(self.write_pos);
        self.action = Action::Run;
    }

    pub(crate) fn buffer(&self) -> &[u8] {
        &self.buffer
    }

    pub(crate) const fn avail(&self) -> u32 {
        self.write_pos - self.read_pos
    }

    pub(crate) const fn unencoded(&self) -> u32 {
        self.write_pos - self.read_pos + self.read_ahead
    }

    pub(crate) fn fill_window(
        &mut self,
        next: Option<&mut Coder>,
        input: &[u8],
        in_pos: &mut usize,
        action: Action,
    ) -> Result<Status, Error> {
        if self.read_pos >= self.size - self.keep_after {
            let off = (self.read_pos - self.keep_before) & !15;
            self.buffer
                .copy_within(off as usize..self.write_pos as usize, 0);
            self.offset += off;
            self.read_pos -= off;
            self.read_limit -= off;
            self.write_pos -= off;
        }
        let res = match next {
            None => {
                let wp = self.write_pos as usize;
                let n = (input.len() - *in_pos).min(self.size as usize - wp);
                let src = &input[*in_pos..*in_pos + n];
                let ov = self.buffer.len().min(wp + n) - wp;
                self.buffer[wp..wp + ov].copy_from_slice(&src[..ov]);
                self.buffer.extend_from_slice(&src[ov..]);
                *in_pos += n;
                self.write_pos = (wp + n) as u32;
                Ok(if action != Action::Run && *in_pos == input.len() {
                    Status::StreamEnd
                } else {
                    Status::Ok
                })
            }
            Some(next) => {
                let mut wp = self.write_pos as usize;
                let len = (wp + (input.len() - *in_pos) + NEXT_FILTERS_BUFFERED_MAX)
                    .min(self.size as usize);
                if self.buffer.len() < len {
                    self.buffer.resize(len, 0);
                }
                let r = next.code(input, in_pos, &mut self.buffer[..len], &mut wp, action);
                self.write_pos = wp as u32;
                r
            }
        };
        let res = match res {
            Ok(Status::StreamEnd) => {
                self.action = action;
                self.read_limit = self.write_pos;
                Ok(Status::Ok)
            }
            other => {
                if self.write_pos > self.keep_after {
                    self.read_limit = self.write_pos - self.keep_after;
                }
                other
            }
        };
        if self.pending > 0 && self.read_pos < self.read_limit {
            let p = self.pending;
            self.pending = 0;
            self.read_pos -= p;
            self.skip_positions(p);
        }
        res
    }

    pub(crate) fn find(&mut self, matches: &mut [Match]) -> (u32, u32) {
        let count = self.step::<true>(matches);
        let mut best = 0;
        if count > 0 {
            let longest = matches[count - 1];
            best = longest.len;
            if best == self.nice_len {
                let first = self.read_pos as usize - 1;
                best = memcmplen(
                    &self.buffer,
                    first,
                    first - longest.dist as usize - 1,
                    best,
                    (self.avail() + 1).min(self.match_len_max),
                );
            }
        }
        self.read_ahead += 1;
        (count as u32, best)
    }

    pub(crate) fn skip(&mut self, amount: u32) {
        if amount != 0 {
            self.skip_positions(amount);
            self.read_ahead += amount;
        }
    }

    fn skip_positions(&mut self, amount: u32) {
        for _ in 0..amount {
            self.step::<false>(&mut []);
        }
    }

    fn step<const FIND: bool>(&mut self, matches: &mut [Match]) -> usize {
        let hb = hash_bytes(self.kind);
        let bt = is_bt(self.kind);
        let avail = self.avail();
        let len_limit = if self.nice_len <= avail {
            self.nice_len
        } else if avail < hb {
            self.read_pos += 1;
            self.pending += 1;
            return 0;
        } else {
            avail
        };
        let cur = self.read_pos as usize;
        let pos = self.read_pos.wrapping_add(self.offset);
        let (mut d2, mut d3, cur_match) = self.update_hash(hb, cur, pos);
        let needed = (self.cyclic_pos as usize + 1) * self.sons_per_pos;
        if self.son.len() < needed {
            self.son.resize(needed, 0);
        }
        let (mut count, mut len_best) = (
            0,
            if hb == 2 {
                1
            } else if hb == 3 {
                2
            } else {
                1
            },
        );
        if FIND && hb >= 3 {
            if d2 < self.cyclic_size && self.buffer[cur - d2 as usize] == self.buffer[cur] {
                matches[0] = Match {
                    len: 2,
                    dist: d2 - 1,
                };
                len_best = 2;
                count = 1;
            }
            if hb == 4
                && d2 != d3
                && d3 < self.cyclic_size
                && self.buffer[cur - d3 as usize] == self.buffer[cur]
            {
                matches[count].dist = d3 - 1;
                len_best = 3;
                count += 1;
                d2 = d3;
            }
            if count != 0 {
                len_best = memcmplen(&self.buffer, cur, cur - d2 as usize, len_best, len_limit);
                matches[count - 1].len = len_best;
                if len_best == len_limit {
                    if bt {
                        tree_step::<false>(
                            &self.buffer,
                            &mut self.son,
                            len_limit,
                            pos,
                            cur,
                            self.depth,
                            self.cyclic_pos,
                            self.cyclic_size,
                            cur_match,
                            &mut [],
                            0,
                            0,
                        );
                    } else {
                        self.son[self.cyclic_pos as usize] = cur_match;
                    }
                    self.move_pos();
                    return count;
                }
            }
            if hb == 4 {
                len_best = len_best.max(3);
            }
        }
        let _ = &mut d3;
        count = if bt {
            tree_step::<FIND>(
                &self.buffer,
                &mut self.son,
                len_limit,
                pos,
                cur,
                self.depth,
                self.cyclic_pos,
                self.cyclic_size,
                cur_match,
                matches,
                count,
                len_best,
            )
        } else if FIND {
            chain_find(
                &self.buffer,
                &mut self.son,
                len_limit,
                pos,
                cur,
                self.depth,
                self.cyclic_pos,
                self.cyclic_size,
                cur_match,
                matches,
                count,
                len_best,
            )
        } else {
            self.son[self.cyclic_pos as usize] = cur_match;
            0
        };
        self.move_pos();
        count
    }

    fn update_hash(&mut self, hb: u32, cur: usize, pos: u32) -> (u32, u32, u32) {
        if hb == 2 {
            let h = usize::from(self.buffer[cur]) | (usize::from(self.buffer[cur + 1]) << 8);
            let m = self.hash[h];
            self.hash[h] = pos;
            return (0, 0, m);
        }
        let b = &self.buffer[cur..cur + hb as usize];
        let t2 = CRC32_TABLE[usize::from(b[0])] ^ u32::from(b[1]);
        let h2 = (t2 & (HASH_2_SIZE - 1)) as usize;
        let d2 = pos.wrapping_sub(self.hash[h2]);
        self.hash[h2] = pos;
        let t3 = t2 ^ (u32::from(b[2]) << 8);
        if hb == 3 {
            let h3 = (HASH_2_SIZE + (t3 & self.hash_mask)) as usize;
            let m = self.hash[h3];
            self.hash[h3] = pos;
            (d2, 0, m)
        } else {
            let h3 = (HASH_2_SIZE + (t3 & (HASH_3_SIZE - 1))) as usize;
            let d3 = pos.wrapping_sub(self.hash[h3]);
            self.hash[h3] = pos;
            let h4 = (HASH_2_SIZE
                + HASH_3_SIZE
                + ((t3 ^ (CRC32_TABLE[usize::from(b[3])] << 5)) & self.hash_mask))
                as usize;
            let m = self.hash[h4];
            self.hash[h4] = pos;
            (d2, d3, m)
        }
    }

    fn move_pos(&mut self) {
        self.cyclic_pos += 1;
        if self.cyclic_pos == self.cyclic_size {
            self.cyclic_pos = 0;
        }
        self.read_pos += 1;
        if self.read_pos.wrapping_add(self.offset) == u32::MAX {
            let sub = u32::MAX - self.cyclic_size;
            for v in self.hash.iter_mut().chain(self.son.iter_mut()) {
                *v = v.saturating_sub(sub);
            }
            self.offset -= sub;
        }
    }
}

const fn slot(cyclic_pos: u32, cyclic_size: u32, delta: u32) -> usize {
    (if delta > cyclic_pos {
        cyclic_pos + cyclic_size - delta
    } else {
        cyclic_pos - delta
    }) as usize
}

fn tree_step<const FIND: bool>(
    buffer: &[u8],
    son: &mut [u32],
    len_limit: u32,
    pos: u32,
    cur: usize,
    mut depth: u32,
    cyclic_pos: u32,
    cyclic_size: u32,
    mut cur_match: u32,
    matches: &mut [Match],
    mut count: usize,
    mut len_best: u32,
) -> usize {
    let (mut ptr0, mut ptr1) = (cyclic_pos as usize * 2 + 1, cyclic_pos as usize * 2);
    let (mut len0, mut len1) = (0, 0);
    loop {
        let delta = pos.wrapping_sub(cur_match);
        if depth == 0 || delta >= cyclic_size {
            (son[ptr0], son[ptr1]) = (0, 0);
            return count;
        }
        depth -= 1;
        let pair = slot(cyclic_pos, cyclic_size, delta) * 2;
        let back = cur - delta as usize;
        let mut len = len0.min(len1);
        if buffer[back + len as usize] == buffer[cur + len as usize] {
            len = memcmplen(buffer, back, cur, len + 1, len_limit);
            if FIND && len_best < len {
                len_best = len;
                matches[count] = Match {
                    len,
                    dist: delta - 1,
                };
                count += 1;
            }
            if len == len_limit {
                (son[ptr1], son[ptr0]) = (son[pair], son[pair + 1]);
                return count;
            }
        }
        if buffer[back + len as usize] < buffer[cur + len as usize] {
            son[ptr1] = cur_match;
            ptr1 = pair + 1;
            cur_match = son[ptr1];
            len1 = len;
        } else {
            son[ptr0] = cur_match;
            ptr0 = pair;
            cur_match = son[ptr0];
            len0 = len;
        }
    }
}

fn chain_find(
    buffer: &[u8],
    son: &mut [u32],
    len_limit: u32,
    pos: u32,
    cur: usize,
    mut depth: u32,
    cyclic_pos: u32,
    cyclic_size: u32,
    mut cur_match: u32,
    matches: &mut [Match],
    mut count: usize,
    mut len_best: u32,
) -> usize {
    son[cyclic_pos as usize] = cur_match;
    loop {
        let delta = pos.wrapping_sub(cur_match);
        if depth == 0 || delta >= cyclic_size {
            return count;
        }
        depth -= 1;
        let back = cur - delta as usize;
        cur_match = son[slot(cyclic_pos, cyclic_size, delta)];
        let best = len_best as usize;
        if buffer[back + best] == buffer[cur + best] && buffer[back] == buffer[cur] {
            let len = memcmplen(buffer, back, cur, 1, len_limit);
            if len_best < len {
                len_best = len;
                matches[count] = Match {
                    len,
                    dist: delta - 1,
                };
                count += 1;
                if len == len_limit {
                    return count;
                }
            }
        }
    }
}

const fn compute_hash_mask(hb: u32, dict_size: u32) -> u32 {
    if hb == 2 {
        return 0xFFFF;
    }
    let mut m = dict_size - 1;
    m |= m >> 1;
    m |= m >> 2;
    m |= m >> 4;
    m |= m >> 8;
    m = (m >> 1) | 0xFFFF;
    if m > (1 << 24) {
        if hb == 3 { (1 << 24) - 1 } else { m >> 1 }
    } else {
        m
    }
}
