use super::trees::{STD_MAX_MATCH, STD_MIN_MATCH};
use super::{BlockState, DeflateFlush, Io, MIN_LOOKAHEAD, State, Strategy};

const HASH_BITS: u32 = 15;
const HASH_MASK: usize = (1 << HASH_BITS) - 1;
const MAX_STORED: usize = u16::MAX as usize;

#[derive(Clone, Copy)]
pub(super) struct LevelConfig {
    pub(super) good: u16,
    pub(super) lazy: u16,
    pub(super) nice: u16,
    pub(super) chain: u16,
    pub(super) fast: bool,
}

pub(super) const LEVELS: [LevelConfig; 10] = [
    LevelConfig {
        good: 0,
        lazy: 0,
        nice: 0,
        chain: 0,
        fast: true,
    },
    LevelConfig {
        good: 4,
        lazy: 4,
        nice: 8,
        chain: 4,
        fast: true,
    },
    LevelConfig {
        good: 4,
        lazy: 5,
        nice: 16,
        chain: 8,
        fast: true,
    },
    LevelConfig {
        good: 4,
        lazy: 6,
        nice: 32,
        chain: 32,
        fast: true,
    },
    LevelConfig {
        good: 4,
        lazy: 4,
        nice: 16,
        chain: 16,
        fast: false,
    },
    LevelConfig {
        good: 8,
        lazy: 16,
        nice: 32,
        chain: 32,
        fast: false,
    },
    LevelConfig {
        good: 8,
        lazy: 16,
        nice: 128,
        chain: 128,
        fast: false,
    },
    LevelConfig {
        good: 8,
        lazy: 32,
        nice: 128,
        chain: 256,
        fast: false,
    },
    LevelConfig {
        good: 32,
        lazy: 128,
        nice: 258,
        chain: 1024,
        fast: false,
    },
    LevelConfig {
        good: 32,
        lazy: 258,
        nice: 258,
        chain: 4096,
        fast: false,
    },
];

#[inline]
fn hash3(window: &[u8], pos: usize) -> usize {
    let v = (u32::from(window[pos]) << 10)
        ^ (u32::from(window[pos + 1]) << 5)
        ^ u32::from(window[pos + 2]);
    (v as usize) & HASH_MASK
}

impl State {
    #[inline]
    pub(super) fn insert_one(&mut self, pos: usize) -> u16 {
        let h = hash3(&self.window, pos);
        let prev = self.head[h];
        let idx = pos as u16;
        if prev != idx {
            let mask = self.window_size - 1;
            self.prev[pos & mask] = prev;
            self.head[h] = idx;
        }
        prev
    }

    pub(super) fn insert_many(&mut self, start: usize, count: usize) {
        for pos in start..start + count {
            self.insert_one(pos);
        }
    }

    fn slide_window(&mut self) {
        let ws = self.window_size;
        self.window.copy_within(ws..2 * ws, 0);
        let ws16 = ws as u16;
        if self.match_start >= ws16 {
            self.match_start -= ws16;
        } else {
            self.match_start = 0;
            self.prev_length = 0;
        }
        self.strstart -= ws;
        self.block_start -= ws as isize;
        self.insert = self.insert.min(self.strstart);
        for e in self.head.iter_mut() {
            *e = e.saturating_sub(ws16);
        }
        for e in self.prev.iter_mut() {
            *e = e.saturating_sub(ws16);
        }
    }

    pub(super) fn fill_window(&mut self, io: &mut Io) {
        loop {
            let mut more = self.window.len() - self.lookahead - self.strstart;
            if self.strstart >= self.window_size + self.max_dist() {
                self.slide_window();
                more += self.window_size;
            }
            if io.in_avail() == 0 {
                break;
            }
            let read = self.read_into_window(io, self.strstart + self.lookahead, more);
            self.lookahead += read;
            if self.lookahead + self.insert >= STD_MIN_MATCH {
                let start = self.strstart - self.insert;
                let count = self
                    .insert
                    .min(self.strstart + self.lookahead - STD_MIN_MATCH + 1 - start);
                self.insert_many(start, count);
                self.insert -= count;
            }
            if self.lookahead >= MIN_LOOKAHEAD || io.in_avail() == 0 {
                break;
            }
        }
    }

    fn longest_match(&self, mut cur: u16) -> (usize, u16) {
        let cfg = &LEVELS[usize::from(self.level)];
        let mut chain = cfg.chain;
        let mut best_len = usize::from(self.prev_length).max(STD_MIN_MATCH - 1);
        let mut best_start = self.match_start;
        if best_len >= usize::from(cfg.good) {
            chain >>= 2;
        }
        let nice = usize::from(cfg.nice).min(self.lookahead);
        let limit = self.strstart.saturating_sub(self.max_dist()) as u16;
        let mask = self.window_size - 1;
        let s = self.strstart;
        let w = &self.window;
        let max_len = self.lookahead.min(STD_MAX_MATCH);

        while chain > 0 && cur > limit && usize::from(cur) < s {
            let m = usize::from(cur);
            if w[m + best_len] == w[s + best_len]
                && w[m] == w[s]
                && w[m + 1] == w[s + 1]
                && w[m + 2] == w[s + 2]
            {
                let mut len = 3;
                while len + 8 <= max_len {
                    let a = u64::from_le_bytes(w[s + len..s + len + 8].try_into().unwrap());
                    let b = u64::from_le_bytes(w[m + len..m + len + 8].try_into().unwrap());
                    let diff = a ^ b;
                    if diff != 0 {
                        len += (diff.trailing_zeros() / 8) as usize;
                        break;
                    }
                    len += 8;
                }
                while len < max_len && w[s + len] == w[m + len] {
                    len += 1;
                }
                if len > best_len {
                    best_len = len;
                    best_start = cur;
                    if best_len >= nice {
                        break;
                    }
                }
            }
            cur = self.prev[m & mask];
            chain -= 1;
        }
        (best_len.min(self.lookahead), best_start)
    }
}

pub(super) fn run_compress(state: &mut State, io: &mut Io, flush: DeflateFlush) -> BlockState {
    if state.level == 0 {
        return deflate_stored(state, io, flush);
    }
    match state.strategy {
        Strategy::HuffmanOnly => deflate_huffman(state, io, flush),
        Strategy::Rle => deflate_rle(state, io, flush),
        Strategy::Default | Strategy::Filtered | Strategy::Fixed => {
            if LEVELS[usize::from(state.level)].fast {
                deflate_fast(state, io, flush)
            } else {
                deflate_slow(state, io, flush)
            }
        }
    }
}

fn deflate_stored(state: &mut State, io: &mut Io, flush: DeflateFlush) -> BlockState {
    let max_block = MAX_STORED.min(state.window_size);
    loop {
        if state.lookahead < max_block && io.in_avail() > 0 {
            if state.strstart + state.lookahead >= state.window.len() {
                state
                    .window
                    .copy_within(state.window_size..2 * state.window_size, 0);
                state.strstart -= state.window_size;
                state.block_start -= state.window_size as isize;
            }
            let space = (state.window.len() - state.strstart - state.lookahead)
                .min(max_block - state.lookahead);
            let read = state.read_into_window(io, state.strstart + state.lookahead, space);
            state.lookahead += read;
        }
        let emit = if state.lookahead >= max_block {
            Some((max_block, false))
        } else if flush == DeflateFlush::Finish && io.in_avail() == 0 {
            Some((state.lookahead, true))
        } else if flush != DeflateFlush::NoFlush && io.in_avail() == 0 {
            if state.lookahead > 0 {
                Some((state.lookahead, false))
            } else {
                return BlockState::BlockDone;
            }
        } else {
            None
        };
        let Some((len, last)) = emit else {
            return BlockState::NeedMore;
        };
        let start = state.strstart;
        state
            .bits
            .stored_block(&state.window[start..start + len], last);
        state.strstart += len;
        state.lookahead -= len;
        state.block_start = state.strstart as isize;
        state.flush_pending(io);
        if last {
            return if state.bits.pending_len() == 0 {
                BlockState::FinishDone
            } else {
                BlockState::FinishStarted
            };
        }
        if io.out_avail() == 0 {
            return BlockState::NeedMore;
        }
    }
}

fn deflate_huffman(state: &mut State, io: &mut Io, flush: DeflateFlush) -> BlockState {
    loop {
        if state.lookahead == 0 {
            state.fill_window(io);
            if state.lookahead == 0 {
                if flush == DeflateFlush::NoFlush {
                    return BlockState::NeedMore;
                }
                break;
            }
        }
        let b = state.window[state.strstart];
        let full = state.tally_literal(b);
        state.strstart += 1;
        state.lookahead -= 1;
        if full && let Some(stop) = state.flush_block_or_stop(io, false) {
            return stop;
        }
    }
    state.insert = 0;
    state.finish_block(io, flush)
}

fn deflate_rle(state: &mut State, io: &mut Io, flush: DeflateFlush) -> BlockState {
    loop {
        if state.lookahead < MIN_LOOKAHEAD {
            state.fill_window(io);
            if state.lookahead < MIN_LOOKAHEAD && flush == DeflateFlush::NoFlush {
                return BlockState::NeedMore;
            }
            if state.lookahead == 0 {
                break;
            }
        }
        let mut run = 0;
        if state.lookahead >= STD_MIN_MATCH && state.strstart > 0 {
            let prev = state.window[state.strstart - 1];
            let max_run = state.lookahead.min(STD_MAX_MATCH);
            while run < max_run && state.window[state.strstart + run] == prev {
                run += 1;
            }
        }
        let full = if run >= STD_MIN_MATCH {
            let full = state.tally_distance(1, run - STD_MIN_MATCH);
            state.strstart += run;
            state.lookahead -= run;
            full
        } else {
            let b = state.window[state.strstart];
            let full = state.tally_literal(b);
            state.strstart += 1;
            state.lookahead -= 1;
            full
        };
        if full && let Some(stop) = state.flush_block_or_stop(io, false) {
            return stop;
        }
    }
    state.insert = 0;
    state.finish_block(io, flush)
}

fn deflate_fast(state: &mut State, io: &mut Io, flush: DeflateFlush) -> BlockState {
    let max_insert = usize::from(LEVELS[usize::from(state.level)].lazy);
    loop {
        if state.lookahead < MIN_LOOKAHEAD {
            state.fill_window(io);
            if state.lookahead < MIN_LOOKAHEAD && flush == DeflateFlush::NoFlush {
                return BlockState::NeedMore;
            }
            if state.lookahead == 0 {
                break;
            }
        }
        let mut mlen = 0;
        if state.lookahead >= STD_MIN_MATCH {
            let head = state.insert_one(state.strstart);
            if head != 0 && state.within_dist(usize::from(head)) {
                let (len, start) = state.longest_match(head);
                state.match_start = start;
                if len >= STD_MIN_MATCH {
                    mlen = len;
                }
            }
        }
        let full = if mlen >= STD_MIN_MATCH {
            let dist = state.strstart - usize::from(state.match_start);
            let full = state.tally_distance(dist, mlen - STD_MIN_MATCH);
            state.lookahead -= mlen;
            if mlen <= max_insert && state.lookahead >= STD_MIN_MATCH {
                state.insert_many(state.strstart + 1, mlen - 1);
            }
            state.strstart += mlen;
            full
        } else {
            let b = state.window[state.strstart];
            let full = state.tally_literal(b);
            state.strstart += 1;
            state.lookahead -= 1;
            full
        };
        if full && let Some(stop) = state.flush_block_or_stop(io, false) {
            return stop;
        }
    }
    state.insert = state.strstart.min(STD_MIN_MATCH - 1);
    state.finish_block(io, flush)
}

fn deflate_slow(state: &mut State, io: &mut Io, flush: DeflateFlush) -> BlockState {
    let max_lazy = LEVELS[usize::from(state.level)].lazy;
    loop {
        if state.lookahead < MIN_LOOKAHEAD {
            state.fill_window(io);
            if state.lookahead < MIN_LOOKAHEAD && flush == DeflateFlush::NoFlush {
                return BlockState::NeedMore;
            }
            if state.lookahead == 0 {
                break;
            }
        }
        let head = if state.lookahead >= STD_MIN_MATCH {
            state.insert_one(state.strstart)
        } else {
            0
        };
        state.prev_match = state.match_start;
        let mut len = STD_MIN_MATCH - 1;
        if head != 0 && state.prev_length < max_lazy && state.within_dist(usize::from(head)) {
            let (found, start) = state.longest_match(head);
            state.match_start = start;
            len = found;
            if len <= 5 && state.strategy == Strategy::Filtered {
                len = STD_MIN_MATCH - 1;
            }
        }
        let prev_len = usize::from(state.prev_length);
        if prev_len >= STD_MIN_MATCH && len <= prev_len {
            let max_ins = state.strstart + state.lookahead - STD_MIN_MATCH;
            let dist = state.strstart - 1 - usize::from(state.prev_match);
            let full = state.tally_distance(dist, prev_len - STD_MIN_MATCH);
            let advance = prev_len - 1;
            state.lookahead -= advance;
            let ins_count = (advance - 1).min(max_ins.saturating_sub(state.strstart));
            if ins_count > 0 {
                state.insert_many(state.strstart + 1, ins_count);
            }
            state.strstart += advance;
            state.prev_length = 0;
            state.match_available = false;
            if full && let Some(stop) = state.flush_block_or_stop(io, false) {
                return stop;
            }
        } else if state.match_available {
            let b = state.window[state.strstart - 1];
            if state.tally_literal(b) {
                state.flush_block_only(io, false);
            }
            state.prev_length = len as u16;
            state.strstart += 1;
            state.lookahead -= 1;
            if io.out_avail() == 0 {
                return BlockState::NeedMore;
            }
        } else {
            state.prev_length = len as u16;
            state.match_available = true;
            state.strstart += 1;
            state.lookahead -= 1;
        }
    }
    if state.match_available {
        let b = state.window[state.strstart - 1];
        state.tally_literal(b);
        state.match_available = false;
        state.prev_length = 0;
    }
    state.insert = state.strstart.min(STD_MIN_MATCH - 1);
    state.finish_block(io, flush)
}
