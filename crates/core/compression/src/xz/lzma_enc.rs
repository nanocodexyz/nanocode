use alloc::boxed::Box;

use super::lzma::{
    ALIGN_BITS, ALIGN_MASK, BIT_MODEL_TOTAL, BIT_MODEL_TOTAL_BITS, DIST_ALIGN, DIST_MODEL_END,
    DIST_MODEL_START, DIST_SLOT_BITS, END_MARKER_DISTANCE, IS_REP, IS_REP0, IS_REP1, IS_REP2,
    LEN_CHOICE, LEN_CHOICE2, LEN_HIGH, LEN_HIGH_BITS, LEN_LOW, LEN_LOW_BITS, LEN_LOW_SYMBOLS,
    LEN_MID, LEN_MID_BITS, LEN_MID_SYMBOLS, LengthKind, MATCH_LEN_MAX, MATCH_LEN_MIN, MOVE_BITS,
    PROBABILITIES, PROBABILITY_INITIAL, RANGE_SHIFT_BITS, RANGE_TOP_VALUE, REPS, State,
    dist_footer, dist_slot_base, dist_special_base, dist_state, encode_lclppb, is_lclppb_valid,
    is_match_idx, is_rep0_long_idx, literal_mask, literal_subcoder_offset,
};
use super::match_finder::{DICT_SIZE_MAX, Match, MatchFinder, hash_bytes};
use super::opt_parser::NormalParser;
use super::stream::{Action, Code, Coder, Error, LzmaOptions, Mode, Status, buffer_copy};

pub(crate) const OPTS: u32 = 1 << 12;
pub(crate) const MATCH_LEN_MIN_U32: u32 = MATCH_LEN_MIN as u32;
pub(crate) const MATCH_LEN_MAX_U32: u32 = MATCH_LEN_MAX as u32;
pub(crate) const REPS_U32: u32 = REPS as u32;
pub(crate) const BACK_LITERAL: u32 = u32::MAX;
pub(crate) const INFINITY_PRICE: u32 = 1 << 30;
const LOOP_INPUT_MAX: u32 = OPTS + 1;
const LZMA2_CHUNK_MAX: u32 = 1 << 16;
const HEADER_MAX: usize = 6;

static PRICES: [u8; 128] = price_table();

const fn price_table() -> [u8; 128] {
    let mut table = [0; 128];
    let mut prob = 8u32;
    while prob < BIT_MODEL_TOTAL {
        let (mut w, mut bits, mut c) = (prob, 0u32, 0);
        while c < 4 {
            w *= w;
            bits <<= 1;
            while w >= (1 << 16) {
                w >>= 1;
                bits += 1;
            }
            c += 1;
        }
        table[(prob >> 4) as usize] = ((BIT_MODEL_TOTAL_BITS << 4) - 15 - bits) as u8;
        prob += 16;
    }
    table
}

pub(crate) const fn dist_slot(dist: u32) -> u32 {
    if dist < 4 {
        dist
    } else {
        let bits = 31 - dist.leading_zeros();
        (bits << 1) + ((dist >> (bits - 1)) & 1)
    }
}

pub(crate) fn bit_price(prob: u16, bit: u32) -> u32 {
    let mask = 0u32.wrapping_sub(bit) & (BIT_MODEL_TOTAL - 1);
    u32::from(PRICES[((u32::from(prob) ^ mask) >> 4) as usize])
}

pub(crate) fn bit_0_price(prob: u16) -> u32 {
    u32::from(PRICES[usize::from(prob >> 4)])
}

pub(crate) fn bit_1_price(prob: u16) -> u32 {
    u32::from(PRICES[((u32::from(prob) ^ (BIT_MODEL_TOTAL - 1)) >> 4) as usize])
}

pub(crate) fn bittree_price(probs: &[u16], base: usize, bits: u32, symbol: u32) -> u32 {
    let (mut price, mut sym) = (0, symbol + (1 << bits));
    while sym > 1 {
        let bit = sym & 1;
        sym >>= 1;
        price += bit_price(probs[base + sym as usize], bit);
    }
    price
}

pub(crate) fn bittree_reverse_price(probs: &[u16], base: usize, bits: u32, mut sym: u32) -> u32 {
    let (mut price, mut idx) = (0, 1);
    for _ in 0..bits {
        let bit = sym & 1;
        sym >>= 1;
        price += bit_price(probs[base + idx], bit);
        idx = (idx << 1) + bit as usize;
    }
    price
}

#[derive(Clone, Copy)]
enum RcSym {
    Bit0(usize),
    Bit1(usize),
    Direct0,
    Direct1,
    Flush,
}

struct RangeEncoder {
    low: u64,
    cache_size: u64,
    range: u32,
    cache: u8,
    count: usize,
    pos: usize,
    symbols: [RcSym; 53],
}

impl RangeEncoder {
    const fn new() -> Self {
        Self {
            low: 0,
            cache_size: 1,
            range: u32::MAX,
            cache: 0,
            count: 0,
            pos: 0,
            symbols: [RcSym::Flush; 53],
        }
    }

    const fn reset(&mut self) {
        (
            self.low,
            self.cache_size,
            self.range,
            self.cache,
            self.count,
            self.pos,
        ) = (0, 1, u32::MAX, 0, 0, 0);
    }

    const fn push(&mut self, sym: RcSym) {
        self.symbols[self.count] = sym;
        self.count += 1;
    }

    const fn bit(&mut self, prob: usize, bit: u32) {
        self.push(if bit == 0 {
            RcSym::Bit0(prob)
        } else {
            RcSym::Bit1(prob)
        });
    }

    fn bittree(&mut self, base: usize, bits: u32, sym: u32) {
        let mut idx = 1;
        for shift in (0..bits).rev() {
            let b = (sym >> shift) & 1;
            self.bit(base + idx, b);
            idx = (idx << 1) + b as usize;
        }
    }

    fn bittree_reverse(&mut self, base: usize, bits: u32, mut sym: u32) {
        let mut idx = 1;
        for _ in 0..bits {
            let b = sym & 1;
            sym >>= 1;
            self.bit(base + idx, b);
            idx = (idx << 1) + b as usize;
        }
    }

    fn shift_low(&mut self, out: &mut [u8], out_pos: &mut usize) -> bool {
        let carry = (self.low >> 32) as u8;
        if (self.low as u32) < 0xFF00_0000 || carry != 0 {
            while self.cache_size > 0 {
                if *out_pos == out.len() {
                    return true;
                }
                out[*out_pos] = self.cache.wrapping_add(carry);
                *out_pos += 1;
                self.cache = 0xFF;
                self.cache_size -= 1;
            }
            self.cache = ((self.low >> 24) & 0xFF) as u8;
        }
        self.cache_size += 1;
        self.low = (self.low & 0x00FF_FFFF) << RANGE_SHIFT_BITS;
        false
    }

    fn encode(&mut self, probs: &mut [u16], out: &mut [u8], out_pos: &mut usize) -> bool {
        while self.pos < self.count {
            if self.range < RANGE_TOP_VALUE {
                if self.shift_low(out, out_pos) {
                    return true;
                }
                self.range <<= RANGE_SHIFT_BITS;
            }
            match self.symbols[self.pos] {
                RcSym::Bit0(i) => {
                    let p = u32::from(probs[i]);
                    self.range = (self.range >> BIT_MODEL_TOTAL_BITS) * p;
                    probs[i] = (p + ((BIT_MODEL_TOTAL - p) >> MOVE_BITS)) as u16;
                }
                RcSym::Bit1(i) => {
                    let p = probs[i];
                    let b = u32::from(p) * (self.range >> BIT_MODEL_TOTAL_BITS);
                    self.low += u64::from(b);
                    self.range -= b;
                    probs[i] = p - (p >> MOVE_BITS);
                }
                RcSym::Direct0 => self.range >>= 1,
                RcSym::Direct1 => {
                    self.range >>= 1;
                    self.low += u64::from(self.range);
                }
                RcSym::Flush => {
                    self.range = u32::MAX;
                    while self.pos < self.count {
                        if self.shift_low(out, out_pos) {
                            return true;
                        }
                        self.pos += 1;
                    }
                    self.reset();
                    return false;
                }
            }
            self.pos += 1;
        }
        (self.count, self.pos) = (0, 0);
        false
    }
}

#[derive(Clone)]
pub struct LzmaState {
    probabilities: Box<[u16; PROBABILITIES]>,
    state: State,
    reps: [u32; REPS],
    position: u64,
    reset: bool,
    properties: bool,
}

impl LzmaState {
    #[must_use]
    pub const fn position(&self) -> u64 {
        self.position
    }
}

pub(crate) struct Model {
    pub(crate) probabilities: [u16; PROBABILITIES],
    pub(crate) lc: u32,
    pub(crate) literal_mask: u32,
    pub(crate) pos_mask: u32,
}

impl Model {
    pub(crate) const fn literal_base(&self, pos: u32, prev: u8) -> usize {
        literal_subcoder_offset(self.lc, self.literal_mask, pos, prev)
    }

    pub(crate) const fn pos_state(&self, pos: u32) -> usize {
        (pos & self.pos_mask) as usize
    }
}

pub(crate) enum Parser {
    Fast,
    Normal(Box<NormalParser>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EncPhase {
    Uninitialized,
    Encoding,
    Flushed,
}

pub(crate) struct LzmaEncoder {
    rc: RangeEncoder,
    pub(crate) model: Model,
    pub(crate) state: State,
    pub(crate) reps: [u32; REPS],
    pub(crate) matches: [Match; MATCH_LEN_MAX + 1],
    pub(crate) matches_count: u32,
    pub(crate) longest_match_length: u32,
    pub(crate) parser: Parser,
    phase: EncPhase,
    writes_end_marker: bool,
    uncompressed_size: u64,
    options: LzmaOptions,
}

impl LzmaEncoder {
    fn new(opts: &LzmaOptions, writes_end_marker: bool) -> Result<(Box<Self>, u32), Error> {
        if !is_lclppb_valid(opts.lc, opts.lp, opts.pb)
            || opts.nice_len < MATCH_LEN_MIN_U32
            || opts.nice_len > MATCH_LEN_MAX_U32
        {
            return Err(Error::Options);
        }
        let nice_len = hash_bytes(opts.match_finder).max(opts.nice_len);
        let parser = match opts.mode {
            Mode::Fast => Parser::Fast,
            Mode::Normal => {
                if opts.dict_size > DICT_SIZE_MAX {
                    return Err(Error::Options);
                }
                Parser::Normal(NormalParser::new(
                    opts.dict_size.next_power_of_two().trailing_zeros() * 2,
                    nice_len + 1 - MATCH_LEN_MIN_U32,
                ))
            }
        };
        let mut enc = Box::new(Self {
            rc: RangeEncoder::new(),
            model: Model {
                probabilities: [PROBABILITY_INITIAL; PROBABILITIES],
                lc: opts.lc,
                literal_mask: literal_mask(opts.lc, opts.lp),
                pos_mask: (1 << opts.pb) - 1,
            },
            state: State::INITIAL,
            reps: [0; REPS],
            matches: [Match::EMPTY; MATCH_LEN_MAX + 1],
            matches_count: 0,
            longest_match_length: 0,
            parser,
            phase: EncPhase::Uninitialized,
            writes_end_marker,
            uncompressed_size: 0,
            options: *opts,
        });
        enc.reset();
        Ok((enc, nice_len))
    }

    fn reset(&mut self) {
        self.rc.reset();
        self.state = State::INITIAL;
        self.reps = [0; REPS];
        self.model.probabilities.fill(PROBABILITY_INITIAL);
        if let Parser::Normal(n) = &mut self.parser {
            n.reset(&self.model.probabilities, 1 << self.options.pb);
        }
    }

    fn encode(
        &mut self,
        mf: &mut MatchFinder,
        out: &mut [u8],
        out_pos: &mut usize,
        limit: Option<u32>,
    ) -> Status {
        if self.phase == EncPhase::Uninitialized {
            if mf.read_pos == mf.read_limit {
                if mf.action == Action::Run {
                    return Status::Ok;
                }
            } else {
                mf.skip(1);
                mf.read_ahead = 0;
                self.rc.bit(is_match_idx(self.state, 0), 0);
                self.rc.bittree(0, 8, u32::from(mf.buffer()[0]));
                self.uncompressed_size += 1;
            }
            self.phase = EncPhase::Encoding;
        }
        if self.rc.encode(&mut self.model.probabilities, out, out_pos) {
            return Status::Ok;
        }
        if self.phase == EncPhase::Flushed {
            return Status::StreamEnd;
        }
        loop {
            if let Some(lim) = limit
                && (mf.read_pos - mf.read_ahead >= lim
                    || *out_pos as u64 + self.rc.cache_size + 4
                        >= u64::from(LZMA2_CHUNK_MAX - LOOP_INPUT_MAX))
            {
                break;
            }
            if mf.read_pos >= mf.read_limit {
                if mf.action == Action::Run {
                    return Status::Ok;
                }
                if mf.read_ahead == 0 {
                    break;
                }
            }
            let pos = self.uncompressed_size as u32;
            let (back, len) = match self.parser {
                Parser::Fast => self.optimum_fast(mf),
                Parser::Normal(_) => self.optimum_normal(mf, pos),
            };
            self.encode_symbol(mf, back, len, pos);
            self.uncompressed_size += u64::from(len);
            if self.rc.encode(&mut self.model.probabilities, out, out_pos) {
                return Status::Ok;
            }
        }
        if self.writes_end_marker {
            let ps = self.model.pos_state(self.uncompressed_size as u32);
            self.rc.bit(is_match_idx(self.state, ps), 1);
            self.rc.bit(IS_REP + self.state.index(), 0);
            self.encode_match(ps, END_MARKER_DISTANCE, MATCH_LEN_MIN_U32);
        }
        for _ in 0..5 {
            self.rc.push(RcSym::Flush);
        }
        if self.rc.encode(&mut self.model.probabilities, out, out_pos) {
            self.phase = EncPhase::Flushed;
            return Status::Ok;
        }
        Status::StreamEnd
    }

    fn encode_symbol(&mut self, mf: &mut MatchFinder, back: u32, len: u32, pos: u32) {
        let ps = self.model.pos_state(pos);
        if back == BACK_LITERAL {
            self.rc.bit(is_match_idx(self.state, ps), 0);
            let idx = (mf.read_pos - mf.read_ahead) as usize;
            let buf = mf.buffer();
            let (cur, base, was_lit) = (
                u32::from(buf[idx]),
                self.model.literal_base(pos, buf[idx - 1]),
                self.state.is_literal(),
            );
            self.state = self.state.after_literal();
            if was_lit {
                self.rc.bittree(base, 8, cur);
            } else {
                let mut mbyte = u32::from(buf[idx - self.reps[0] as usize - 1]);
                let (mut off, mut sym) = (0x100u32, cur + 0x100);
                while sym < 0x1_0000 {
                    mbyte <<= 1;
                    let mbit = mbyte & off;
                    self.rc
                        .bit(base + (off + mbit + (sym >> 8)) as usize, (sym >> 7) & 1);
                    sym <<= 1;
                    off &= !(mbyte ^ sym);
                }
            }
        } else {
            self.rc.bit(is_match_idx(self.state, ps), 1);
            if back < REPS_U32 {
                self.rc.bit(IS_REP + self.state.index(), 1);
                self.encode_rep_match(ps, back, len);
            } else {
                self.rc.bit(IS_REP + self.state.index(), 0);
                self.encode_match(ps, back - REPS_U32, len);
            }
        }
        mf.read_ahead -= len;
    }

    fn encode_length(&mut self, kind: LengthKind, ps: usize, len: u32) {
        let base = kind.base();
        let mut rem = len - MATCH_LEN_MIN_U32;
        if rem < LEN_LOW_SYMBOLS as u32 {
            self.rc.bit(base + LEN_CHOICE, 0);
            self.rc
                .bittree(base + LEN_LOW + ps * LEN_LOW_SYMBOLS, LEN_LOW_BITS, rem);
        } else {
            self.rc.bit(base + LEN_CHOICE, 1);
            rem -= LEN_LOW_SYMBOLS as u32;
            if rem < LEN_MID_SYMBOLS as u32 {
                self.rc.bit(base + LEN_CHOICE2, 0);
                self.rc
                    .bittree(base + LEN_MID + ps * LEN_MID_SYMBOLS, LEN_MID_BITS, rem);
            } else {
                self.rc.bit(base + LEN_CHOICE2, 1);
                self.rc
                    .bittree(base + LEN_HIGH, LEN_HIGH_BITS, rem - LEN_MID_SYMBOLS as u32);
            }
        }
        if let Parser::Normal(n) = &mut self.parser {
            n.length_encoded(&self.model.probabilities, kind, ps);
        }
    }

    fn encode_match(&mut self, ps: usize, dist: u32, len: u32) {
        self.state = self.state.after_match();
        self.encode_length(LengthKind::Match, ps, len);
        let slot = dist_slot(dist);
        self.rc
            .bittree(dist_slot_base(dist_state(len)), DIST_SLOT_BITS, slot);
        if slot >= DIST_MODEL_START {
            let (fb, base) = dist_footer(slot);
            let red = dist - base;
            if slot < DIST_MODEL_END {
                self.rc
                    .bittree_reverse(dist_special_base(base, slot), fb, red);
            } else {
                let val = red >> ALIGN_BITS;
                for shift in (0..fb - ALIGN_BITS).rev() {
                    self.rc.push(if (val >> shift) & 1 == 0 {
                        RcSym::Direct0
                    } else {
                        RcSym::Direct1
                    });
                }
                self.rc
                    .bittree_reverse(DIST_ALIGN, ALIGN_BITS, red & ALIGN_MASK);
                if let Parser::Normal(n) = &mut self.parser {
                    n.align_price_count += 1;
                }
            }
        }
        self.reps = [dist, self.reps[0], self.reps[1], self.reps[2]];
        if let Parser::Normal(n) = &mut self.parser {
            n.match_price_count += 1;
        }
    }

    fn encode_rep_match(&mut self, ps: usize, rep: u32, len: u32) {
        let s = self.state.index();
        if rep == 0 {
            self.rc.bit(IS_REP0 + s, 0);
            self.rc
                .bit(is_rep0_long_idx(self.state, ps), u32::from(len != 1));
        } else {
            let d = self.reps[rep as usize];
            self.rc.bit(IS_REP0 + s, 1);
            if rep == 1 {
                self.rc.bit(IS_REP1 + s, 0);
            } else {
                self.rc.bit(IS_REP1 + s, 1);
                self.rc.bit(IS_REP2 + s, rep - 2);
                if rep == 3 {
                    self.reps[3] = self.reps[2];
                }
                self.reps[2] = self.reps[1];
            }
            (self.reps[1], self.reps[0]) = (self.reps[0], d);
        }
        if len == 1 {
            self.state = self.state.after_short_rep();
        } else {
            self.encode_length(LengthKind::Rep, ps, len);
            self.state = self.state.after_long_rep();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lzma2Seq {
    Init,
    LzmaEncode,
    UncompressedCopy,
}

struct Lzma2Encoder {
    seq: Lzma2Seq,
    lzma: Box<LzmaEncoder>,
    options: LzmaOptions,
    need_props: bool,
    need_state_reset: bool,
    need_dict_reset: bool,
    uncompressed: usize,
    compressed: usize,
    buf_pos: usize,
    buf_end: usize,
    buf: [u8; HEADER_MAX + LZMA2_CHUNK_MAX as usize],
}

impl Lzma2Encoder {
    fn new(opts: &LzmaOptions) -> Result<(Box<Self>, u32, u32), Error> {
        let (lzma, nice_len) = LzmaEncoder::new(opts, false)?;
        let before = if OPTS + opts.dict_size < LZMA2_CHUNK_MAX {
            LZMA2_CHUNK_MAX - opts.dict_size
        } else {
            OPTS
        };
        Ok((
            Box::new(Self {
                seq: Lzma2Seq::Init,
                lzma,
                options: *opts,
                need_props: true,
                need_state_reset: false,
                need_dict_reset: true,
                uncompressed: 0,
                compressed: 0,
                buf_pos: 0,
                buf_end: 0,
                buf: [0; HEADER_MAX + LZMA2_CHUNK_MAX as usize],
            }),
            before,
            nice_len,
        ))
    }

    fn encode(&mut self, mf: &mut MatchFinder, out: &mut [u8], out_pos: &mut usize) -> Status {
        while *out_pos < out.len() {
            if self.buf_pos < self.buf_end {
                buffer_copy(&self.buf[..self.buf_end], &mut self.buf_pos, out, out_pos);
                if self.buf_pos < self.buf_end {
                    return Status::Ok;
                }
                continue;
            }
            match self.seq {
                Lzma2Seq::Init => {
                    if mf.unencoded() == 0 {
                        if mf.action == Action::Finish {
                            out[*out_pos] = 0;
                            *out_pos += 1;
                        }
                        return if mf.action == Action::Run {
                            Status::Ok
                        } else {
                            Status::StreamEnd
                        };
                    }
                    if self.need_state_reset {
                        self.lzma.reset();
                    }
                    (
                        self.uncompressed,
                        self.compressed,
                        self.buf_pos,
                        self.buf_end,
                    ) = (0, 0, 0, 0);
                    self.seq = Lzma2Seq::LzmaEncode;
                }
                Lzma2Seq::LzmaEncode => {
                    let left = (1u32 << 21) - self.uncompressed as u32;
                    let limit = if left < mf.match_len_max {
                        0
                    } else {
                        mf.read_pos - mf.read_ahead + left - mf.match_len_max
                    };
                    let start = mf.read_pos - mf.read_ahead;
                    let st = self.lzma.encode(
                        mf,
                        &mut self.buf[HEADER_MAX..],
                        &mut self.compressed,
                        Some(limit),
                    );
                    self.uncompressed += (mf.read_pos - mf.read_ahead - start) as usize;
                    if st != Status::StreamEnd {
                        return Status::Ok;
                    }
                    let comp = self.compressed;
                    if comp >= self.uncompressed {
                        self.uncompressed += mf.read_ahead as usize;
                        self.lzma.uncompressed_size += u64::from(mf.read_ahead);
                        mf.read_ahead = 0;
                        let u = self.uncompressed - 1;
                        self.buf[..3].copy_from_slice(&[
                            if self.need_dict_reset { 1 } else { 2 },
                            (u >> 8) as u8,
                            u as u8,
                        ]);
                        (self.buf_pos, self.buf_end) = (0, 3);
                        (self.need_dict_reset, self.need_state_reset) = (false, true);
                        self.seq = Lzma2Seq::UncompressedCopy;
                    } else {
                        let p = if self.need_props {
                            self.buf[0] = 0x80 + (if self.need_dict_reset { 3 } else { 2 } << 5);
                            0
                        } else {
                            self.buf[1] = if self.need_state_reset { 0xA0 } else { 0x80 };
                            1
                        };
                        let (u, c) = (self.uncompressed - 1, comp - 1);
                        self.buf[p] += (u >> 16) as u8;
                        self.buf[p + 1] = (u >> 8) as u8;
                        self.buf[p + 2] = u as u8;
                        self.buf[p + 3] = (c >> 8) as u8;
                        self.buf[p + 4] = c as u8;
                        if self.need_props {
                            self.buf[p + 5] = encode_lclppb(&self.options).expect("valid");
                        }
                        (self.buf_pos, self.buf_end) = (p, comp + HEADER_MAX);
                        (self.need_props, self.need_state_reset, self.need_dict_reset) =
                            (false, false, false);
                        self.seq = Lzma2Seq::Init;
                    }
                }
                Lzma2Seq::UncompressedCopy => {
                    let n = (out.len() - *out_pos).min(self.uncompressed);
                    let start = mf.read_pos as usize - self.uncompressed;
                    out[*out_pos..*out_pos + n].copy_from_slice(&mf.buffer()[start..start + n]);
                    *out_pos += n;
                    self.uncompressed -= n;
                    if self.uncompressed != 0 {
                        return Status::Ok;
                    }
                    self.seq = Lzma2Seq::Init;
                }
            }
        }
        Status::Ok
    }
}

enum EncPayload {
    Lzma1(Box<LzmaEncoder>),
    Lzma2(Box<Lzma2Encoder>),
}

struct LzEncoder {
    mf: MatchFinder,
    payload: EncPayload,
    next: Option<Coder>,
}

impl Code for LzEncoder {
    fn lzma_state(&self) -> Option<LzmaState> {
        match &self.payload {
            EncPayload::Lzma2(e)
                if self.next.is_none()
                    && e.seq == Lzma2Seq::Init
                    && e.buf_pos == e.buf_end
                    && self.mf.unencoded() == 0 =>
            {
                assert!(e.lzma.phase != EncPhase::Flushed);
                Some(LzmaState {
                    probabilities: Box::new(e.lzma.model.probabilities),
                    state: e.lzma.state,
                    reps: e.lzma.reps,
                    position: e.lzma.uncompressed_size,
                    reset: e.need_state_reset,
                    properties: e.need_props,
                })
            }
            _ => None,
        }
    }

    fn code(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        out: &mut [u8],
        out_pos: &mut usize,
        action: Action,
    ) -> Result<Status, Error> {
        while *out_pos < out.len() && (*in_pos < input.len() || action != Action::Run) {
            if self.mf.action == Action::Run && self.mf.read_pos >= self.mf.read_limit {
                let st = self
                    .mf
                    .fill_window(self.next.as_mut(), input, in_pos, action)?;
                if st != Status::Ok {
                    return Ok(st);
                }
            }
            let st = match &mut self.payload {
                EncPayload::Lzma1(e) => e.encode(&mut self.mf, out, out_pos, None),
                EncPayload::Lzma2(e) => e.encode(&mut self.mf, out, out_pos),
            };
            if st != Status::Ok {
                self.mf.action = Action::Run;
                return Ok(st);
            }
        }
        Ok(Status::Ok)
    }
}

pub(crate) fn lzma1_encoder(opts: &LzmaOptions, next: Option<Coder>) -> Result<Coder, Error> {
    let (enc, nice_len) = LzmaEncoder::new(opts, true)?;
    let mf = MatchFinder::new(opts, OPTS, LOOP_INPUT_MAX, MATCH_LEN_MAX_U32, nice_len)?;
    Ok(Box::new(LzEncoder {
        mf,
        payload: EncPayload::Lzma1(enc),
        next,
    }))
}

pub(crate) fn lzma2_encoder(opts: &LzmaOptions, next: Option<Coder>) -> Result<Coder, Error> {
    let (enc, before, nice_len) = Lzma2Encoder::new(opts)?;
    let mf = MatchFinder::new(opts, before, LOOP_INPUT_MAX, MATCH_LEN_MAX_U32, nice_len)?;
    Ok(Box::new(LzEncoder {
        mf,
        payload: EncPayload::Lzma2(enc),
        next,
    }))
}

pub(crate) fn lzma2_resumed(
    opts: &LzmaOptions,
    window: &[u8],
    position: u64,
    state: Option<&LzmaState>,
) -> Result<Coder, Error> {
    let (mut enc, before, nice_len) = Lzma2Encoder::new(opts)?;
    let mut mf = MatchFinder::new(opts, before, LOOP_INPUT_MAX, MATCH_LEN_MAX_U32, nice_len)?;
    mf.prime(window);
    enc.need_dict_reset = false;
    match state {
        Some(s) => (enc.need_props, enc.need_state_reset) = (s.properties, s.reset),
        None => enc.need_props = true,
    }
    assert!(mf.read_pos > 0 || state.is_none());
    if mf.read_pos > 0 {
        enc.lzma.phase = EncPhase::Encoding;
    }
    enc.lzma.uncompressed_size = position;
    if let Some(s) = state {
        assert_eq!(s.position, position);
        enc.lzma.model.probabilities = *s.probabilities;
        enc.lzma.state = s.state;
        enc.lzma.reps = s.reps;
        if let Parser::Normal(n) = &mut enc.lzma.parser {
            n.reset(&enc.lzma.model.probabilities, 1 << enc.lzma.options.pb);
        }
    }
    Ok(Box::new(LzEncoder {
        mf,
        payload: EncPayload::Lzma2(enc),
        next: None,
    }))
}
