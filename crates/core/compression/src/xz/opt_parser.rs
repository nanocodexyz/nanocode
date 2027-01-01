use alloc::boxed::Box;
use alloc::vec;

use super::lzma::{
    ALIGN_BITS, ALIGN_MASK, ALIGN_SIZE, DIST_ALIGN, DIST_MODEL_END, DIST_MODEL_START,
    DIST_SLOT_BITS, DIST_SLOTS, DIST_STATES, FULL_DISTANCES, IS_REP, IS_REP0, IS_REP1, IS_REP2,
    LEN_CHOICE, LEN_CHOICE2, LEN_HIGH, LEN_HIGH_BITS, LEN_LOW, LEN_LOW_BITS, LEN_LOW_SYMBOLS,
    LEN_MID, LEN_MID_BITS, LEN_MID_SYMBOLS, LEN_SYMBOLS, LengthKind, POSITION_STATES_MAX, REPS,
    State, dist_footer, dist_slot_base, dist_special_base, dist_state, is_match_idx,
    is_rep0_long_idx,
};
use super::lzma_enc::{
    BACK_LITERAL, INFINITY_PRICE, LzmaEncoder, MATCH_LEN_MAX_U32, MATCH_LEN_MIN_U32, Model, OPTS,
    Parser, REPS_U32, bit_0_price, bit_1_price, bit_price, bittree_price, bittree_reverse_price,
    dist_slot,
};
use super::match_finder::{MatchFinder, memcmplen, not_equal_16};

const fn change_pair(small: u32, big: u32) -> bool {
    (big >> 7) > small
}

#[derive(Clone, Copy)]
struct Optimal {
    state: State,
    prev_1_is_literal: bool,
    prev_2: bool,
    pos_prev_2: u32,
    back_prev_2: u32,
    price: u32,
    pos_prev: u32,
    back_prev: u32,
    backs: [u32; REPS],
}

impl Optimal {
    const INITIAL: Self = Self {
        state: State::INITIAL,
        prev_1_is_literal: false,
        prev_2: false,
        pos_prev_2: 0,
        back_prev_2: 0,
        price: 0,
        pos_prev: 0,
        back_prev: 0,
        backs: [0; REPS],
    };

    const fn try_set(&mut self, price: u32, pos_prev: u32, back_prev: u32) -> bool {
        if price < self.price {
            self.price = price;
            self.pos_prev = pos_prev;
            self.back_prev = back_prev;
            self.prev_1_is_literal = false;
            return true;
        }
        false
    }
}

struct LengthPrices {
    prices: [[u32; LEN_SYMBOLS]; POSITION_STATES_MAX],
    table_size: u32,
    counters: [u32; POSITION_STATES_MAX],
}

impl LengthPrices {
    const fn new(table_size: u32) -> Self {
        Self {
            prices: [[0; LEN_SYMBOLS]; POSITION_STATES_MAX],
            table_size,
            counters: [0; POSITION_STATES_MAX],
        }
    }

    fn update(&mut self, probs: &[u16], base: usize, ps: usize) {
        self.counters[ps] = self.table_size;
        let a0 = bit_0_price(probs[base + LEN_CHOICE]);
        let a1 = bit_1_price(probs[base + LEN_CHOICE]);
        let b0 = a1 + bit_0_price(probs[base + LEN_CHOICE2]);
        let b1 = a1 + bit_1_price(probs[base + LEN_CHOICE2]);
        let (low, mid, high) = (
            base + LEN_LOW + ps * LEN_LOW_SYMBOLS,
            base + LEN_MID + ps * LEN_MID_SYMBOLS,
            base + LEN_HIGH,
        );
        for (i, price) in self.prices[ps]
            .iter_mut()
            .enumerate()
            .take(self.table_size as usize)
        {
            let sym = i as u32;
            *price = if i < LEN_LOW_SYMBOLS {
                a0 + bittree_price(probs, low, LEN_LOW_BITS, sym)
            } else if i < LEN_LOW_SYMBOLS + LEN_MID_SYMBOLS {
                b0 + bittree_price(probs, mid, LEN_MID_BITS, sym - LEN_LOW_SYMBOLS as u32)
            } else {
                b1 + bittree_price(
                    probs,
                    high,
                    LEN_HIGH_BITS,
                    sym - (LEN_LOW_SYMBOLS + LEN_MID_SYMBOLS) as u32,
                )
            };
        }
    }

    const fn price(&self, len: u32, ps: usize) -> u32 {
        self.prices[ps][(len - MATCH_LEN_MIN_U32) as usize]
    }
}

pub(crate) struct NormalParser {
    match_len_prices: LengthPrices,
    rep_len_prices: LengthPrices,
    dist_slot_prices: [[u32; DIST_SLOTS]; DIST_STATES],
    dist_prices: [[u32; FULL_DISTANCES]; DIST_STATES],
    dist_table_size: u32,
    pub(crate) match_price_count: u32,
    align_prices: [u32; ALIGN_SIZE],
    pub(crate) align_price_count: u32,
    opts_end: u32,
    opts_cur: u32,
    opts: Box<[Optimal]>,
}

impl NormalParser {
    pub(crate) fn new(dist_table_size: u32, len_table_size: u32) -> Box<Self> {
        Box::new(Self {
            match_len_prices: LengthPrices::new(len_table_size),
            rep_len_prices: LengthPrices::new(len_table_size),
            dist_slot_prices: [[0; DIST_SLOTS]; DIST_STATES],
            dist_prices: [[0; FULL_DISTANCES]; DIST_STATES],
            dist_table_size,
            match_price_count: u32::MAX / 2,
            align_prices: [0; ALIGN_SIZE],
            align_price_count: u32::MAX / 2,
            opts_end: 0,
            opts_cur: 0,
            opts: vec![Optimal::INITIAL; OPTS as usize].into_boxed_slice(),
        })
    }

    pub(crate) fn reset(&mut self, probs: &[u16], pos_states: usize) {
        for ps in 0..pos_states {
            self.match_len_prices
                .update(probs, LengthKind::Match.base(), ps);
            self.rep_len_prices
                .update(probs, LengthKind::Rep.base(), ps);
        }
        (
            self.match_price_count,
            self.align_price_count,
            self.opts_end,
            self.opts_cur,
        ) = (u32::MAX / 2, u32::MAX / 2, 0, 0);
    }

    pub(crate) fn length_encoded(&mut self, probs: &[u16], kind: LengthKind, ps: usize) {
        let lp = match kind {
            LengthKind::Match => &mut self.match_len_prices,
            LengthKind::Rep => &mut self.rep_len_prices,
        };
        lp.counters[ps] -= 1;
        if lp.counters[ps] == 0 {
            lp.update(probs, kind.base(), ps);
        }
    }

    fn fill_dist_prices(&mut self, probs: &[u16]) {
        let size = self.dist_table_size as usize;
        for ds in 0..DIST_STATES {
            let sp = &mut self.dist_slot_prices[ds];
            for (slot, price) in sp.iter_mut().enumerate().take(size) {
                *price = bittree_price(probs, dist_slot_base(ds), DIST_SLOT_BITS, slot as u32);
            }
            for slot in DIST_MODEL_END as usize..size {
                sp[slot] += ((slot as u32 >> 1) - 1 - ALIGN_BITS) << 4;
            }
            self.dist_prices[ds][..DIST_MODEL_START as usize]
                .copy_from_slice(&sp[..DIST_MODEL_START as usize]);
        }
        for dist in DIST_MODEL_START..FULL_DISTANCES as u32 {
            let slot = dist_slot(dist);
            let (fb, base) = dist_footer(slot);
            let price =
                bittree_reverse_price(probs, dist_special_base(base, slot), fb, dist - base);
            for ds in 0..DIST_STATES {
                self.dist_prices[ds][dist as usize] =
                    price + self.dist_slot_prices[ds][slot as usize];
            }
        }
        self.match_price_count = 0;
    }

    const fn dist_len_price(&self, dist: u32, len: u32, ps: usize) -> u32 {
        let ds = dist_state(len);
        let p = if dist < FULL_DISTANCES as u32 {
            self.dist_prices[ds][dist as usize]
        } else {
            self.dist_slot_prices[ds][dist_slot(dist) as usize]
                + self.align_prices[(dist & ALIGN_MASK) as usize]
        };
        p + self.match_len_prices.price(len, ps)
    }

    fn extend(&mut self, len_end: &mut u32, target: u32) {
        while *len_end < target {
            *len_end += 1;
            self.opts[*len_end as usize].price = INFINITY_PRICE;
        }
    }

    fn backward(&mut self, mut cur: usize) -> (u32, u32) {
        self.opts_end = cur as u32;
        let (mut pos_mem, mut back_mem) =
            (self.opts[cur].pos_prev as usize, self.opts[cur].back_prev);
        while cur > 0 {
            let opt = self.opts[cur];
            if opt.prev_1_is_literal {
                self.opts[pos_mem].back_prev = BACK_LITERAL;
                self.opts[pos_mem].prev_1_is_literal = false;
                self.opts[pos_mem].pos_prev = pos_mem as u32 - 1;
                if opt.prev_2 {
                    let prev = &mut self.opts[pos_mem - 1];
                    prev.prev_1_is_literal = false;
                    prev.pos_prev = opt.pos_prev_2;
                    prev.back_prev = opt.back_prev_2;
                }
            }
            let (pos_prev, back_cur) = (pos_mem, back_mem);
            (back_mem, pos_mem) = (
                self.opts[pos_prev].back_prev,
                self.opts[pos_prev].pos_prev as usize,
            );
            (self.opts[pos_prev].back_prev, self.opts[pos_prev].pos_prev) = (back_cur, cur as u32);
            cur = pos_prev;
        }
        self.opts_cur = self.opts[0].pos_prev;
        (self.opts[0].back_prev, self.opts[0].pos_prev)
    }

    fn try_lit_rep0(
        &mut self,
        model: &Model,
        buffer: &[u8],
        buf: usize,
        pos: u32,
        cur: u32,
        len_end: &mut u32,
        back: usize,
        lt: u32,
        lt2: u32,
        price: u32,
        st: State,
        back2: Option<u32>,
    ) {
        let (lit_pos, base_price, s2) = match back2 {
            Some(_) => {
                let lp = pos.wrapping_add(lt);
                let ps1 = model.pos_state(lp);
                let i = lt as usize;
                let p = price
                    + bit_0_price(model.probabilities[is_match_idx(st, ps1)])
                    + literal_price(
                        model,
                        lp,
                        buffer[buf + i - 1],
                        true,
                        buffer[back + i],
                        buffer[buf + i],
                    );
                (lp, p, st.after_literal())
            }
            None => (pos, price, st.after_literal()),
        };
        let ps2 = model.pos_state(lit_pos.wrapping_add(1));
        let offset = cur + lt + 1 + lt2;
        self.extend(len_end, offset);
        let total = base_price
            + bit_1_price(model.probabilities[is_match_idx(s2, ps2)])
            + bit_1_price(model.probabilities[IS_REP + s2.index()])
            + self.rep_len_prices.price(lt2, ps2)
            + pure_rep_price(model, 0, s2, ps2);
        let opt = &mut self.opts[offset as usize];
        if total < opt.price {
            opt.price = total;
            opt.pos_prev = cur + lt + 1;
            opt.back_prev = 0;
            opt.prev_1_is_literal = true;
            if let Some(b2) = back2 {
                (opt.prev_2, opt.pos_prev_2, opt.back_prev_2) = (true, cur, b2);
            } else {
                opt.prev_2 = false;
            }
        }
    }
}

fn literal_price(model: &Model, pos: u32, prev: u8, matched: bool, mbyte: u8, sym: u8) -> u32 {
    let (base, probs) = (model.literal_base(pos, prev), &model.probabilities);
    if !matched {
        return bittree_price(probs, base, 8, u32::from(sym));
    }
    let (mut price, mut mb, mut off, mut s) =
        (0, u32::from(mbyte), 0x100u32, u32::from(sym) + 0x100);
    while s < 0x1_0000 {
        mb <<= 1;
        let mbit = mb & off;
        price += bit_price(probs[base + (off + mbit + (s >> 8)) as usize], (s >> 7) & 1);
        s <<= 1;
        off &= !(mb ^ s);
    }
    price
}

fn pure_rep_price(model: &Model, rep: u32, st: State, ps: usize) -> u32 {
    let (probs, s) = (&model.probabilities, st.index());
    if rep == 0 {
        bit_0_price(probs[IS_REP0 + s]) + bit_1_price(probs[is_rep0_long_idx(st, ps)])
    } else {
        let p = bit_1_price(probs[IS_REP0 + s]);
        if rep == 1 {
            p + bit_0_price(probs[IS_REP1 + s])
        } else {
            p + bit_1_price(probs[IS_REP1 + s]) + bit_price(probs[IS_REP2 + s], rep - 2)
        }
    }
}

fn ext_len(buf_slice: &[u8], buf: usize, back: usize, lt: u32, avail: u32, nice: u32) -> u32 {
    let start = lt + 1;
    let limit = avail.min(start + nice);
    if start < limit {
        memcmplen(buf_slice, buf, back, start, limit) - start
    } else {
        0
    }
}

impl LzmaEncoder {
    pub(crate) fn optimum_fast(&mut self, mf: &mut MatchFinder) -> (u32, u32) {
        let nice_len = mf.nice_len;
        let (mut len_main, mut count) = if mf.read_ahead == 0 {
            let (c, l) = mf.find(&mut self.matches);
            (l, c)
        } else {
            (self.longest_match_length, self.matches_count)
        };
        let buf = mf.read_pos as usize - 1;
        let avail = (mf.avail() + 1).min(MATCH_LEN_MAX_U32);
        if avail < 2 {
            return (BACK_LITERAL, 1);
        }
        let (mut rep_len, mut rep_idx, buffer) = (0, 0, mf.buffer());
        for i in 0..REPS {
            let back = buf - self.reps[i] as usize - 1;
            if !not_equal_16(buffer, buf, back) {
                let len = memcmplen(buffer, buf, back, 2, avail);
                if len >= nice_len {
                    mf.skip(len - 1);
                    return (i as u32, len);
                }
                if len > rep_len {
                    (rep_idx, rep_len) = (i as u32, len);
                }
            }
        }
        if len_main >= nice_len {
            let back = self.matches[count as usize - 1].dist + REPS_U32;
            mf.skip(len_main - 1);
            return (back, len_main);
        }
        let mut back_main = 0;
        if len_main >= 2 {
            back_main = self.matches[count as usize - 1].dist;
            while count > 1
                && len_main == self.matches[count as usize - 2].len + 1
                && change_pair(self.matches[count as usize - 2].dist, back_main)
            {
                count -= 1;
                (len_main, back_main) = (
                    self.matches[count as usize - 1].len,
                    self.matches[count as usize - 1].dist,
                );
            }
            if len_main == 2 && back_main >= 0x80 {
                len_main = 1;
            }
        }
        if rep_len >= 2
            && (rep_len + 1 >= len_main
                || (rep_len + 2 >= len_main && back_main > (1 << 9))
                || (rep_len + 3 >= len_main && back_main > (1 << 15)))
        {
            mf.skip(rep_len - 1);
            return (rep_idx, rep_len);
        }
        if len_main < 2 || avail <= 2 {
            return (BACK_LITERAL, 1);
        }
        let (c, longest) = mf.find(&mut self.matches);
        (self.matches_count, self.longest_match_length) = (c, longest);
        if longest >= 2 {
            let nd = self.matches[c as usize - 1].dist;
            if (longest >= len_main && nd < back_main)
                || (longest == len_main + 1 && !change_pair(back_main, nd))
                || longest > len_main + 1
                || (longest + 1 >= len_main && len_main >= 3 && change_pair(nd, back_main))
            {
                return (BACK_LITERAL, 1);
            }
        }
        let (nb, limit, buffer) = (buf + 1, (len_main - 1).max(2) as usize, mf.buffer());
        for &rep in &self.reps {
            let back = nb - rep as usize - 1;
            if buffer[nb..nb + limit] == buffer[back..back + limit] {
                return (BACK_LITERAL, 1);
            }
        }
        mf.skip(len_main - 2);
        (back_main + REPS_U32, len_main)
    }

    pub(crate) fn optimum_normal(&mut self, mf: &mut MatchFinder, position: u32) -> (u32, u32) {
        let Self {
            model,
            state,
            reps: enc_reps,
            matches,
            matches_count,
            longest_match_length,
            parser,
            ..
        } = self;
        let Parser::Normal(n) = parser else {
            unreachable!()
        };
        if n.opts_end != n.opts_cur {
            let cur = n.opts_cur;
            let opt = n.opts[cur as usize];
            n.opts_cur = opt.pos_prev;
            return (opt.back_prev, opt.pos_prev - cur);
        }
        if mf.read_ahead == 0 {
            if n.match_price_count >= 128 {
                n.fill_dist_prices(&model.probabilities);
            }
            if n.align_price_count >= ALIGN_SIZE as u32 {
                for (i, p) in n.align_prices.iter_mut().enumerate() {
                    *p = bittree_reverse_price(
                        &model.probabilities,
                        DIST_ALIGN,
                        ALIGN_BITS,
                        i as u32,
                    );
                }
                n.align_price_count = 0;
            }
        }
        let nice_len = mf.nice_len;
        let (len_main, mcount) = if mf.read_ahead == 0 {
            let (c, l) = mf.find(matches);
            (l, c)
        } else {
            (*longest_match_length, *matches_count)
        };
        let avail0 = (mf.avail() + 1).min(MATCH_LEN_MAX_U32);
        if avail0 < 2 {
            return (BACK_LITERAL, 1);
        }
        let (buf0, buffer) = (mf.read_pos as usize - 1, mf.buffer());
        let (mut rep_lens, mut rep_max_idx) = ([0u32; REPS], 0);
        for i in 0..REPS {
            let back = buf0 - enc_reps[i] as usize - 1;
            if !not_equal_16(buffer, buf0, back) {
                rep_lens[i] = memcmplen(buffer, buf0, back, 2, avail0);
            }
            if rep_lens[i] > rep_lens[rep_max_idx] {
                rep_max_idx = i;
            }
        }
        if rep_lens[rep_max_idx] >= nice_len {
            mf.skip(rep_lens[rep_max_idx] - 1);
            return (rep_max_idx as u32, rep_lens[rep_max_idx]);
        }
        if len_main >= nice_len {
            let back = matches[mcount as usize - 1].dist + REPS_U32;
            mf.skip(len_main - 1);
            return (back, len_main);
        }
        let (cur_byte, match_byte) = (buffer[buf0], buffer[buf0 - enc_reps[0] as usize - 1]);
        if len_main < 2 && cur_byte != match_byte && rep_lens[rep_max_idx] < 2 {
            return (BACK_LITERAL, 1);
        }
        let (ps0, s0) = (model.pos_state(position), *state);
        n.opts[0].state = s0;
        n.opts[1].price = INFINITY_PRICE;
        let lit_p = bit_0_price(model.probabilities[is_match_idx(s0, ps0)])
            + literal_price(
                model,
                position,
                buffer[buf0 - 1],
                !s0.is_literal(),
                match_byte,
                cur_byte,
            );
        n.opts[1].try_set(lit_p, 0, BACK_LITERAL);
        let match_p = bit_1_price(model.probabilities[is_match_idx(s0, ps0)]);
        let rep_match_p = match_p + bit_1_price(model.probabilities[IS_REP + s0.index()]);
        if match_byte == cur_byte {
            let sr = rep_match_p
                + bit_0_price(model.probabilities[IS_REP0 + s0.index()])
                + bit_0_price(model.probabilities[is_rep0_long_idx(s0, ps0)]);
            n.opts[1].try_set(sr, 0, 0);
        }
        let mut len_end = len_main.max(rep_lens[rep_max_idx]);
        if len_end < 2 {
            return (n.opts[1].back_prev, 1);
        }
        n.opts[0].backs = *enc_reps;
        for l in 2..=len_end as usize {
            n.opts[l].price = INFINITY_PRICE;
        }
        for (ri, &rl) in rep_lens.iter().enumerate() {
            if rl >= 2 {
                let p = rep_match_p + pure_rep_price(model, ri as u32, s0, ps0);
                for l in (2..=rl).rev() {
                    n.opts[l as usize].try_set(p + n.rep_len_prices.price(l, ps0), 0, ri as u32);
                }
            }
        }
        let normal_p = match_p + bit_0_price(model.probabilities[IS_REP + s0.index()]);
        let len_start = if rep_lens[0] >= 2 { rep_lens[0] + 1 } else { 2 };
        if len_start <= len_main {
            let mut idx = 0;
            while len_start > matches[idx].len {
                idx += 1;
            }
            for l in len_start..=len_main {
                let d = matches[idx].dist;
                n.opts[l as usize].try_set(normal_p + n.dist_len_price(d, l, ps0), 0, d + REPS_U32);
                if l == matches[idx].len {
                    idx += 1;
                    if idx == mcount as usize {
                        break;
                    }
                }
            }
        }
        let (mut reps, mut cur) = (*enc_reps, 1u32);
        while cur < len_end {
            let (mc, longest) = mf.find(matches);
            (*matches_count, *longest_match_length) = (mc, longest);
            if longest >= nice_len {
                break;
            }
            let buf_avail_full = (mf.avail() + 1).min(OPTS - 1 - cur);
            let (buffer, buf, pos, cu) = (
                mf.buffer(),
                mf.read_pos as usize - 1,
                position.wrapping_add(cur),
                cur as usize,
            );
            let opt_cur = n.opts[cu];
            let mut pp = opt_cur.pos_prev as usize;
            let mut st = if opt_cur.prev_1_is_literal {
                pp -= 1;
                let s = if opt_cur.prev_2 {
                    let s = n.opts[opt_cur.pos_prev_2 as usize].state;
                    if opt_cur.back_prev_2 < REPS_U32 {
                        s.after_long_rep()
                    } else {
                        s.after_match()
                    }
                } else {
                    n.opts[pp].state
                };
                s.after_literal()
            } else {
                n.opts[pp].state
            };
            if pp == cu - 1 {
                st = if opt_cur.back_prev == 0 {
                    st.after_short_rep()
                } else {
                    st.after_literal()
                };
            } else {
                let back = if opt_cur.prev_1_is_literal && opt_cur.prev_2 {
                    pp = opt_cur.pos_prev_2 as usize;
                    st = st.after_long_rep();
                    opt_cur.back_prev_2
                } else {
                    let b = opt_cur.back_prev;
                    st = if b < REPS_U32 {
                        st.after_long_rep()
                    } else {
                        st.after_match()
                    };
                    b
                };
                let pb = n.opts[pp].backs;
                if back < REPS_U32 {
                    let b = back as usize;
                    reps[0] = pb[b];
                    reps[1..=b].copy_from_slice(&pb[..b]);
                    reps[b + 1..].copy_from_slice(&pb[b + 1..]);
                } else {
                    reps[0] = back - REPS_U32;
                    reps[1..].copy_from_slice(&pb[..REPS - 1]);
                }
            }
            (n.opts[cu].state, n.opts[cu].backs) = (st, reps);
            let (cur_price, cbyte, mbyte, ps) = (
                n.opts[cu].price,
                buffer[buf],
                buffer[buf - reps[0] as usize - 1],
                model.pos_state(pos),
            );
            let cur_and_1 = cur_price
                + bit_0_price(model.probabilities[is_match_idx(st, ps)])
                + literal_price(model, pos, buffer[buf - 1], !st.is_literal(), mbyte, cbyte);
            let mut next_is_lit = n.opts[cu + 1].try_set(cur_and_1, cur, BACK_LITERAL);
            let mp = cur_price + bit_1_price(model.probabilities[is_match_idx(st, ps)]);
            let rmp = mp + bit_1_price(model.probabilities[IS_REP + st.index()]);
            let next = &mut n.opts[cu + 1];
            if mbyte == cbyte && !(next.pos_prev < cur && next.back_prev == 0) {
                let sr = rmp
                    + bit_0_price(model.probabilities[IS_REP0 + st.index()])
                    + bit_0_price(model.probabilities[is_rep0_long_idx(st, ps)]);
                if sr <= next.price {
                    (
                        next.price,
                        next.pos_prev,
                        next.back_prev,
                        next.prev_1_is_literal,
                    ) = (sr, cur, 0, false);
                    next_is_lit = true;
                }
            }
            if buf_avail_full >= 2 {
                let buf_avail = buf_avail_full.min(nice_len);
                if !next_is_lit && mbyte != cbyte {
                    let back = buf - reps[0] as usize - 1;
                    let lt = memcmplen(buffer, buf, back, 1, buf_avail_full.min(nice_len + 1)) - 1;
                    if lt >= 2 {
                        n.try_lit_rep0(
                            model,
                            buffer,
                            buf,
                            pos,
                            cur,
                            &mut len_end,
                            back,
                            0,
                            lt,
                            cur_and_1,
                            st,
                            None,
                        );
                    }
                }
                let mut start_len = 2;
                for (ri, &rep) in reps.iter().enumerate() {
                    let back = buf - rep as usize - 1;
                    if not_equal_16(buffer, buf, back) {
                        continue;
                    }
                    let lt = memcmplen(buffer, buf, back, 2, buf_avail);
                    n.extend(&mut len_end, cur + lt);
                    let p = rmp + pure_rep_price(model, ri as u32, st, ps);
                    for l in (2..=lt).rev() {
                        n.opts[(cur + l) as usize].try_set(
                            p + n.rep_len_prices.price(l, ps),
                            cur,
                            ri as u32,
                        );
                    }
                    if ri == 0 {
                        start_len = lt + 1;
                    }
                    let lt2 = ext_len(buffer, buf, back, lt, buf_avail_full, nice_len);
                    if lt2 >= 2 {
                        n.try_lit_rep0(
                            model,
                            buffer,
                            buf,
                            pos,
                            cur,
                            &mut len_end,
                            back,
                            lt,
                            lt2,
                            p + n.rep_len_prices.price(lt, ps),
                            st.after_long_rep(),
                            Some(ri as u32),
                        );
                    }
                }
                let (mut count, mut new_len) = (mc as usize, longest);
                if new_len > buf_avail {
                    new_len = buf_avail;
                    count = 0;
                    while new_len > matches[count].len {
                        count += 1;
                    }
                    matches[count].len = new_len;
                    count += 1;
                }
                if new_len >= start_len {
                    n.extend(&mut len_end, cur + new_len);
                    let nmp = mp + bit_0_price(model.probabilities[IS_REP + st.index()]);
                    let mut idx = 0;
                    while start_len > matches[idx].len {
                        idx += 1;
                    }
                    for lt in start_len..=new_len {
                        let cb = matches[idx].dist;
                        let total = nmp + n.dist_len_price(cb, lt, ps);
                        n.opts[(cur + lt) as usize].try_set(total, cur, cb + REPS_U32);
                        if lt == matches[idx].len {
                            let back = buf - cb as usize - 1;
                            let lt2 = ext_len(buffer, buf, back, lt, buf_avail_full, nice_len);
                            if lt2 >= 2 {
                                n.try_lit_rep0(
                                    model,
                                    buffer,
                                    buf,
                                    pos,
                                    cur,
                                    &mut len_end,
                                    back,
                                    lt,
                                    lt2,
                                    total,
                                    st.after_match(),
                                    Some(cb + REPS_U32),
                                );
                            }
                            idx += 1;
                            if idx == count {
                                break;
                            }
                        }
                    }
                }
            }
            cur += 1;
        }
        n.backward(cur as usize)
    }
}
