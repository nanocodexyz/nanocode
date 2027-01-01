use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use super::lzma::{
    ALIGN_BITS, ALIGN_SIZE, BIT_MODEL_TOTAL, BIT_MODEL_TOTAL_BITS, DICT_SIZE_MIN, DIST_ALIGN,
    DIST_MODEL_END, DIST_MODEL_START, DIST_SLOT, DIST_SLOTS, DIST_SPECIAL, END_MARKER_DISTANCE,
    IS_MATCH, IS_REP, IS_REP0, IS_REP0_LONG, IS_REP1, IS_REP2, LEN_CHOICE, LEN_CHOICE2, LEN_HIGH,
    LEN_HIGH_SYMBOLS, LEN_LOW, LEN_LOW_SYMBOLS, LEN_MID, LEN_MID_SYMBOLS, LITERAL,
    LITERAL_CODER_SIZE, LengthKind, MATCH_LEN, MATCH_LEN_MIN, MOVE_BITS, POSITION_STATES_MAX,
    PROBABILITIES, PROBABILITY_INITIAL, RANGE_SHIFT_BITS, RANGE_TOP_VALUE, REP_LEN, STATES, State,
    decode_lclppb, dist_state, is_lclppb_valid, literal_mask, literal_subcoder_offset,
};
use super::stream::{Action, Code, Coder, Error, LzmaOptions, Status, buffer_copy};

const REPEAT_MAX: usize = 288;
const REPEAT_AREA: usize = 2 * REPEAT_MAX;
const FAST_IN_REQUIRED: usize = 24;

struct Dictionary {
    buf: Vec<u8>,
    pos: usize,
    full: usize,
    limit: usize,
    size: usize,
    wrapped: bool,
    need_reset: bool,
}

impl Dictionary {
    fn new(dict_size: u32) -> Result<Self, Error> {
        let dict = usize::try_from(dict_size)
            .map_err(|_| Error::Memory)?
            .max(DICT_SIZE_MIN as usize);
        if dict > usize::MAX - 15 - REPEAT_AREA {
            return Err(Error::Memory);
        }
        let size = dict.next_multiple_of(16) + REPEAT_AREA;
        let mut buf = Vec::new();
        buf.try_reserve_exact(size).map_err(|_| Error::Memory)?;
        buf.resize(REPEAT_AREA, 0);
        Ok(Self {
            buf,
            pos: REPEAT_AREA,
            full: 0,
            limit: REPEAT_AREA,
            size,
            wrapped: false,
            need_reset: false,
        })
    }

    fn reset(&mut self) {
        self.pos = REPEAT_AREA;
        self.full = 0;
        self.buf[REPEAT_AREA - 1] = 0;
        self.wrapped = false;
        self.need_reset = false;
    }

    #[inline(always)]
    fn back(&self, dist: u32) -> usize {
        let d = dist as usize;
        if d < self.pos {
            self.pos - d - 1
        } else {
            self.pos + (self.size - REPEAT_MAX) - d - 1
        }
    }

    #[inline(always)]
    fn get(&self, dist: u32) -> u8 {
        self.buf[self.back(dist)]
    }

    #[inline(always)]
    const fn update_full(&mut self) {
        if !self.wrapped {
            self.full = self.pos - REPEAT_AREA;
        }
    }

    #[inline(always)]
    fn put(&mut self, byte: u8) {
        if self.pos < self.buf.len() {
            self.buf[self.pos] = byte;
        } else {
            self.buf.push(byte);
        }
        self.pos += 1;
        self.update_full();
    }

    #[inline(always)]
    fn repeat(&mut self, dist: u32, len: &mut u32) -> bool {
        let left = (self.limit - self.pos).min(*len as usize);
        *len -= left as u32;
        let back = self.back(dist);
        let end = self.pos + left;
        if end > self.buf.len() {
            self.buf.resize(end, 0);
        }
        if (dist as usize) < left {
            for i in 0..left {
                self.buf[self.pos + i] = self.buf[back + i];
            }
        } else {
            self.buf.copy_within(back..back + left, self.pos);
        }
        self.pos = end;
        self.update_full();
        *len != 0
    }
}

#[derive(Clone, Copy)]
struct RangeCursor<'a> {
    range: u32,
    code: u32,
    input: &'a [u8],
    pos: usize,
}

impl RangeCursor<'_> {
    #[inline(always)]
    fn normalize<const SAFE: bool>(&mut self) -> bool {
        if self.range < RANGE_TOP_VALUE {
            if SAFE && self.pos >= self.input.len() {
                return false;
            }
            self.range <<= RANGE_SHIFT_BITS;
            self.code = (self.code << RANGE_SHIFT_BITS) | u32::from(self.input[self.pos]);
            self.pos += 1;
        }
        true
    }

    #[inline(always)]
    fn decide(&mut self, prob: &mut u16) -> bool {
        let cur = u32::from(*prob);
        let bound = (self.range >> BIT_MODEL_TOTAL_BITS) * cur;
        let bit = self.code >= bound;
        let mask = 0u32.wrapping_sub(u32::from(bit));
        self.range = (bound & !mask) | (self.range.wrapping_sub(bound) & mask);
        self.code -= bound & mask;
        let delta_inc = ((BIT_MODEL_TOTAL - cur) >> MOVE_BITS) & !mask;
        let delta_dec = (cur >> MOVE_BITS) & mask;
        *prob = (cur + delta_inc - delta_dec) as u16;
        bit
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SymExit {
    Copy(u32),
    End,
    Corrupt,
    NeedsInput,
}

struct StepCtx<'a, 'b, const SAFE: bool> {
    probs: &'a mut [u16; PROBABILITIES],
    rc: &'a mut RangeCursor<'b>,
    journal: [(usize, u16); 32],
    jlen: usize,
}

impl<const SAFE: bool> StepCtx<'_, '_, SAFE> {
    #[inline(always)]
    fn bit(&mut self, idx: usize) -> Result<bool, SymExit> {
        if !self.rc.normalize::<SAFE>() {
            return Err(SymExit::NeedsInput);
        }
        if SAFE {
            self.journal[self.jlen] = (idx, self.probs[idx]);
            self.jlen += 1;
        }
        Ok(self.rc.decide(&mut self.probs[idx]))
    }

    #[inline(always)]
    fn direct(&mut self, val: u32) -> Result<u32, SymExit> {
        if !self.rc.normalize::<SAFE>() {
            return Err(SymExit::NeedsInput);
        }
        self.rc.range >>= 1;
        self.rc.code = self.rc.code.wrapping_sub(self.rc.range);
        let mask = 0u32.wrapping_sub(self.rc.code >> 31);
        self.rc.code = self.rc.code.wrapping_add(self.rc.range & mask);
        Ok((val << 1).wrapping_add(mask.wrapping_add(1)))
    }

    #[inline(always)]
    fn bittree<const SYMS: usize>(&mut self, base: usize) -> Result<u32, SymExit> {
        let mut sym = 1usize;
        for _ in 0..SYMS.trailing_zeros() {
            sym = (sym << 1) | usize::from(self.bit(base + sym)?);
        }
        Ok((sym - SYMS) as u32)
    }

    #[inline(always)]
    fn len(&mut self, kind: LengthKind, ps: usize) -> Result<u32, SymExit> {
        let base = kind.base();
        if !self.bit(base + LEN_CHOICE)? {
            return Ok(
                self.bittree::<LEN_LOW_SYMBOLS>(base + LEN_LOW + ps * LEN_LOW_SYMBOLS)?
                    + MATCH_LEN_MIN as u32,
            );
        }
        if !self.bit(base + LEN_CHOICE2)? {
            return Ok(
                self.bittree::<LEN_MID_SYMBOLS>(base + LEN_MID + ps * LEN_MID_SYMBOLS)?
                    + (MATCH_LEN_MIN + LEN_LOW_SYMBOLS) as u32,
            );
        }
        Ok(self.bittree::<LEN_HIGH_SYMBOLS>(base + LEN_HIGH)?
            + (MATCH_LEN_MIN + LEN_LOW_SYMBOLS + LEN_MID_SYMBOLS) as u32)
    }
}

#[derive(Clone, Copy)]
struct Registers {
    state: State,
    reps: [u32; 4],
}

struct Lzma1Decoder {
    probs: Box<[u16; PROBABILITIES]>,
    range: u32,
    code: u32,
    init_left: u8,
    regs: Registers,
    pos_mask: usize,
    lc: u32,
    lit_mask: u32,
    uncompressed_size: Option<u64>,
    allow_end_marker: bool,
    pending_copy: u32,
    buf: [u8; 64],
    buf_len: usize,
    needs_input: bool,
}

impl Lzma1Decoder {
    fn new() -> Self {
        Self {
            probs: vec![0; PROBABILITIES]
                .into_boxed_slice()
                .try_into()
                .expect("probs"),
            range: u32::MAX,
            code: 0,
            init_left: 5,
            regs: Registers {
                state: State::INITIAL,
                reps: [0; 4],
            },
            pos_mask: 0,
            lc: 0,
            lit_mask: 0,
            uncompressed_size: None,
            allow_end_marker: true,
            pending_copy: 0,
            buf: [0; 64],
            buf_len: 0,
            needs_input: false,
        }
    }

    fn reset(&mut self, lc: u32, lp: u32, pb: u32) {
        let pos_states = 1usize << pb;
        self.pos_mask = pos_states - 1;
        self.lc = lc;
        self.lit_mask = literal_mask(lc, lp);
        let p = &mut *self.probs;
        p[LITERAL..LITERAL + (LITERAL_CODER_SIZE << (lc + lp))].fill(PROBABILITY_INITIAL);
        for s in 0..STATES {
            let row = s * POSITION_STATES_MAX;
            p[IS_MATCH + row..IS_MATCH + row + pos_states].fill(PROBABILITY_INITIAL);
            p[IS_REP0_LONG + row..IS_REP0_LONG + row + pos_states].fill(PROBABILITY_INITIAL);
        }
        p[IS_REP..IS_REP0_LONG].fill(PROBABILITY_INITIAL);
        p[DIST_SLOT..MATCH_LEN].fill(PROBABILITY_INITIAL);
        for base in [MATCH_LEN, REP_LEN] {
            p[base + LEN_CHOICE] = PROBABILITY_INITIAL;
            p[base + LEN_CHOICE2] = PROBABILITY_INITIAL;
            p[base + LEN_LOW..base + LEN_LOW + pos_states * LEN_LOW_SYMBOLS]
                .fill(PROBABILITY_INITIAL);
            p[base + LEN_MID..base + LEN_MID + pos_states * LEN_MID_SYMBOLS]
                .fill(PROBABILITY_INITIAL);
            p[base + LEN_HIGH..base + LEN_HIGH + LEN_HIGH_SYMBOLS].fill(PROBABILITY_INITIAL);
        }
        self.regs = Registers {
            state: State::INITIAL,
            reps: [0; 4],
        };
        (self.range, self.code, self.init_left) = (u32::MAX, 0, 5);
        (self.pending_copy, self.buf_len) = (0, 0);
    }

    #[inline(always)]
    fn decode_symbol<const SAFE: bool>(
        &mut self,
        dict: &mut Dictionary,
        rc: &mut RangeCursor<'_>,
        end_marker_valid: bool,
        end_marker_only: bool,
    ) -> Result<(), SymExit> {
        let (snap_rc, snap_regs) = (*rc, self.regs);
        let mut ctx = StepCtx::<SAFE> {
            probs: &mut self.probs,
            rc,
            journal: [(0, 0); 32],
            jlen: 0,
        };
        let res = Self::decode_step(
            &mut ctx,
            &mut self.regs,
            self.pos_mask,
            self.lc,
            self.lit_mask,
            dict,
            end_marker_valid,
            end_marker_only,
        );
        if SAFE && res == Err(SymExit::NeedsInput) {
            for &(idx, val) in ctx.journal[..ctx.jlen].iter().rev() {
                ctx.probs[idx] = val;
            }
            *rc = snap_rc;
            self.regs = snap_regs;
        }
        res
    }

    #[inline(always)]
    fn decode_step<const SAFE: bool>(
        ctx: &mut StepCtx<'_, '_, SAFE>,
        regs: &mut Registers,
        pos_mask: usize,
        lc: u32,
        lit_mask: u32,
        dict: &mut Dictionary,
        end_marker_valid: bool,
        end_marker_only: bool,
    ) -> Result<(), SymExit> {
        let ps = dict.pos & pos_mask;
        let state = regs.state;
        let sidx = state.index();
        if !ctx.bit(IS_MATCH + sidx * POSITION_STATES_MAX + ps)? {
            if end_marker_only {
                return Err(SymExit::Corrupt);
            }
            let base = LITERAL
                + literal_subcoder_offset(
                    lc,
                    lit_mask,
                    (dict.pos & 15) as u32,
                    dict.buf[dict.pos - 1],
                );
            regs.state = state.after_literal();
            let mut sym = 1usize;
            if state.is_literal() {
                for _ in 0..8 {
                    sym = (sym << 1) | usize::from(ctx.bit(base + sym)?);
                }
            } else {
                let (mut mbyte, mut off) = (usize::from(dict.get(regs.reps[0])), 0x100usize);
                for _ in 0..8 {
                    mbyte <<= 1;
                    let mbit = mbyte & off;
                    let b = ctx.bit(base + off + mbit + sym)?;
                    sym = (sym << 1) | usize::from(b);
                    off &= if b { mbit } else { !mbit };
                }
            }
            dict.put((sym & 0xFF) as u8);
            return Ok(());
        }
        let mut len = if !ctx.bit(IS_REP + sidx)? {
            regs.state = state.after_match();
            regs.reps = [regs.reps[0], regs.reps[0], regs.reps[1], regs.reps[2]];
            let len = ctx.len(LengthKind::Match, ps)?;
            let slot = ctx.bittree::<DIST_SLOTS>(DIST_SLOT + dist_state(len) * DIST_SLOTS)?;
            let rep0 = if slot < DIST_MODEL_START {
                slot
            } else if slot < DIST_MODEL_END {
                let limit = (slot >> 1) - 1;
                let mut r = (2 + (slot & 1)) << limit;
                let base = DIST_SPECIAL + r as usize - slot as usize - 1;
                let mut rev = 1usize;
                for i in 0..limit {
                    let b = ctx.bit(base + rev)?;
                    rev = (rev << 1) | usize::from(b);
                    r += u32::from(b) << i;
                }
                r
            } else {
                let mut r = 2 + (slot & 1);
                for _ in 0..(slot >> 1) - 1 - ALIGN_BITS {
                    r = ctx.direct(r)?;
                }
                r <<= ALIGN_BITS;
                let (mut align, mut off) = (0usize, 1usize);
                while off < ALIGN_SIZE {
                    if ctx.bit(DIST_ALIGN + off + align)? {
                        align += off;
                    }
                    off <<= 1;
                }
                r + align as u32
            };
            regs.reps[0] = rep0;
            if rep0 == END_MARKER_DISTANCE {
                if !end_marker_valid {
                    return Err(SymExit::Corrupt);
                }
                if !ctx.rc.normalize::<SAFE>() {
                    return Err(SymExit::NeedsInput);
                }
                return Err(if ctx.rc.code == 0 {
                    SymExit::End
                } else {
                    SymExit::Corrupt
                });
            }
            if end_marker_only || dict.full <= rep0 as usize {
                return Err(SymExit::Corrupt);
            }
            len
        } else {
            if end_marker_only || dict.full == 0 {
                return Err(SymExit::Corrupt);
            }
            if !ctx.bit(IS_REP0 + sidx)? {
                if !ctx.bit(IS_REP0_LONG + sidx * POSITION_STATES_MAX + ps)? {
                    regs.state = state.after_short_rep();
                    dict.put(dict.get(regs.reps[0]));
                    return Ok(());
                }
            } else if !ctx.bit(IS_REP1 + sidx)? {
                regs.reps.swap(0, 1);
            } else {
                let d = if ctx.bit(IS_REP2 + sidx)? {
                    let d = regs.reps[3];
                    regs.reps[3] = regs.reps[2];
                    d
                } else {
                    regs.reps[2]
                };
                regs.reps[2] = regs.reps[1];
                regs.reps[1] = regs.reps[0];
                regs.reps[0] = d;
            }
            regs.state = state.after_long_rep();
            ctx.len(LengthKind::Rep, ps)?
        };
        if dict.repeat(regs.reps[0], &mut len) {
            Err(SymExit::Copy(len))
        } else {
            Ok(())
        }
    }

    fn step_safe(
        &mut self,
        dict: &mut Dictionary,
        input: &[u8],
        pos: &mut usize,
        might_finish: bool,
    ) -> Result<(), SymExit> {
        let mut rc = RangeCursor {
            range: self.range,
            code: self.code,
            input,
            pos: *pos,
        };
        let res = if dict.pos == dict.limit {
            if !might_finish {
                return Ok(());
            }
            if !rc.normalize::<true>() {
                return Err(SymExit::NeedsInput);
            }
            if rc.code == 0 {
                Err(SymExit::End)
            } else if !self.allow_end_marker {
                Err(SymExit::Corrupt)
            } else {
                self.decode_symbol::<true>(dict, &mut rc, true, true)
            }
        } else {
            self.decode_symbol::<true>(dict, &mut rc, self.uncompressed_size.is_none(), false)
        };
        if res != Err(SymExit::NeedsInput) {
            (self.range, self.code, *pos) = (rc.range, rc.code, rc.pos);
        }
        res
    }

    const fn apply_exit(&mut self, exit: SymExit) -> Result<Status, Error> {
        match exit {
            SymExit::Copy(rem) => {
                self.pending_copy = rem;
                Ok(Status::Ok)
            }
            SymExit::End => Ok(Status::StreamEnd),
            SymExit::Corrupt => Err(Error::Data),
            SymExit::NeedsInput => {
                self.needs_input = true;
                Ok(Status::Ok)
            }
        }
    }

    fn finish(&mut self, mut res: Result<Status, Error>, produced: usize) -> Result<Status, Error> {
        if let Some(size) = self.uncompressed_size {
            let rem = size - produced as u64;
            self.uncompressed_size = Some(rem);
            if rem == 0 && res == Ok(Status::Ok) && self.pending_copy > 0 {
                res = Err(Error::Data);
            }
        }
        if res == Ok(Status::StreamEnd) {
            (self.range, self.code, self.init_left) = (u32::MAX, 0, 5);
            (self.pending_copy, self.buf_len) = (0, 0);
        }
        res
    }

    fn decode(
        &mut self,
        dict: &mut Dictionary,
        input: &[u8],
        in_pos: &mut usize,
    ) -> Result<Status, Error> {
        self.needs_input = false;
        while self.init_left > 0 {
            let Some(&b) = input.get(*in_pos) else {
                self.needs_input = true;
                return Ok(Status::Ok);
            };
            if self.init_left == 5 && b != 0 {
                return Err(Error::Data);
            }
            self.code = (self.code << RANGE_SHIFT_BITS) | u32::from(b);
            *in_pos += 1;
            self.init_left -= 1;
        }
        let (start, orig_limit) = (dict.pos, dict.limit);
        let mut might_finish = false;
        if let Some(size) = self.uncompressed_size
            && size <= (orig_limit - start) as u64
        {
            dict.limit = start + size as usize;
            might_finish = true;
        }
        let mut res = Ok(Status::Ok);
        if self.pending_copy > 0 && dict.repeat(self.regs.reps[0], &mut self.pending_copy) {
            dict.limit = orig_limit;
            return self.finish(Ok(Status::Ok), dict.pos - start);
        }
        if self.buf_len > 0 && (dict.pos < dict.limit || might_finish) {
            let avail = (self.buf.len() - self.buf_len).min(input.len() - *in_pos);
            let mut local = self.buf;
            local[self.buf_len..self.buf_len + avail]
                .copy_from_slice(&input[*in_pos..*in_pos + avail]);
            let mut p = 0;
            let r = self.step_safe(dict, &local[..self.buf_len + avail], &mut p, might_finish);
            if r == Err(SymExit::NeedsInput) {
                self.buf = local;
                self.buf_len += avail;
                *in_pos += avail;
                self.needs_input = true;
                dict.limit = orig_limit;
                return self.finish(Ok(Status::Ok), dict.pos - start);
            }
            *in_pos += p - self.buf_len;
            self.buf_len = 0;
            if let Err(exit) = r {
                res = self.apply_exit(exit);
            }
        }
        let fast_end = input.len().saturating_sub(FAST_IN_REQUIRED);
        if res == Ok(Status::Ok)
            && self.pending_copy == 0
            && self.buf_len == 0
            && *in_pos < fast_end
            && dict.pos < dict.limit
        {
            let mut rc = RangeCursor {
                range: self.range,
                code: self.code,
                input,
                pos: *in_pos,
            };
            let em_valid = self.uncompressed_size.is_none();
            while rc.pos < fast_end && dict.pos < dict.limit {
                if let Err(exit) = self.decode_symbol::<false>(dict, &mut rc, em_valid, false) {
                    res = self.apply_exit(exit);
                    break;
                }
            }
            (self.range, self.code, *in_pos) = (rc.range, rc.code, rc.pos);
        }
        while res == Ok(Status::Ok)
            && self.pending_copy == 0
            && self.buf_len == 0
            && (dict.pos < dict.limit || might_finish)
        {
            let mut p = 0;
            match self.step_safe(dict, &input[*in_pos..], &mut p, might_finish) {
                Ok(()) => *in_pos += p,
                Err(SymExit::NeedsInput) => {
                    let rem = input.len() - *in_pos;
                    self.buf[..rem].copy_from_slice(&input[*in_pos..]);
                    self.buf_len = rem;
                    *in_pos = input.len();
                    self.needs_input = true;
                    break;
                }
                Err(exit) => {
                    *in_pos += p;
                    res = self.apply_exit(exit);
                    break;
                }
            }
        }
        dict.limit = orig_limit;
        self.finish(res, dict.pos - start)
    }
}

enum Lzma2Seq {
    Control,
    Header {
        control: u8,
        buf: [u8; 5],
        pos: usize,
        need: usize,
    },
    Lzma(usize),
    Copy(usize),
}

struct Lzma2Decoder {
    seq: Lzma2Seq,
    lzma: Lzma1Decoder,
    props: Option<(u32, u32, u32)>,
    need_props: bool,
    need_dict_reset: bool,
}

impl Lzma2Decoder {
    fn new(primed: bool) -> Self {
        Self {
            seq: Lzma2Seq::Control,
            lzma: Lzma1Decoder::new(),
            props: None,
            need_props: true,
            need_dict_reset: !primed,
        }
    }

    fn decode(
        &mut self,
        dict: &mut Dictionary,
        input: &[u8],
        in_pos: &mut usize,
    ) -> Result<Status, Error> {
        while *in_pos < input.len() || matches!(self.seq, Lzma2Seq::Lzma(_)) {
            match &mut self.seq {
                Lzma2Seq::Control => {
                    let c = input[*in_pos];
                    *in_pos += 1;
                    if c == 0 {
                        return Ok(Status::StreamEnd);
                    }
                    if c >= 0xE0 || c == 0x01 {
                        self.need_props = true;
                        self.need_dict_reset = true;
                    } else if self.need_dict_reset {
                        return Err(Error::Data);
                    }
                    let need = if c >= 0xC0 {
                        self.need_props = false;
                        5
                    } else if c >= 0x80 {
                        if self.need_props {
                            return Err(Error::Data);
                        }
                        if c >= 0xA0 {
                            let (lc, lp, pb) = self.props.expect("props");
                            self.lzma.reset(lc, lp, pb);
                        }
                        4
                    } else if c <= 0x02 {
                        2
                    } else {
                        return Err(Error::Data);
                    };
                    self.seq = Lzma2Seq::Header {
                        control: c,
                        buf: [0; 5],
                        pos: 0,
                        need,
                    };
                    if self.need_dict_reset {
                        self.need_dict_reset = false;
                        dict.need_reset = true;
                        return Ok(Status::Ok);
                    }
                }
                Lzma2Seq::Header {
                    control,
                    buf,
                    pos,
                    need,
                } => {
                    buffer_copy(input, in_pos, &mut buf[..*need], pos);
                    if *pos < *need {
                        return Ok(Status::Ok);
                    }
                    let (c, b, need) = (*control, *buf, *need);
                    if c >= 0x80 {
                        let uncomp = ((usize::from(c & 0x1F) << 16)
                            | (usize::from(b[0]) << 8)
                            | usize::from(b[1]))
                            + 1;
                        let comp = ((usize::from(b[2]) << 8) | usize::from(b[3])) + 1;
                        if need == 5 {
                            let p = decode_lclppb(b[4]).ok_or(Error::Data)?;
                            self.props = Some(p);
                            self.lzma.reset(p.0, p.1, p.2);
                        }
                        self.lzma.uncompressed_size = Some(uncomp as u64);
                        self.lzma.allow_end_marker = false;
                        self.seq = Lzma2Seq::Lzma(comp);
                    } else {
                        self.seq =
                            Lzma2Seq::Copy(((usize::from(b[0]) << 8) | usize::from(b[1])) + 1);
                    }
                }
                Lzma2Seq::Lzma(comp) => {
                    let start = *in_pos;
                    let end = (start + *comp).min(input.len());
                    let st = self.lzma.decode(dict, &input[..end], in_pos)?;
                    *comp -= *in_pos - start;
                    if st == Status::Ok {
                        return if *comp == 0 && self.lzma.needs_input {
                            Err(Error::Data)
                        } else {
                            Ok(Status::Ok)
                        };
                    }
                    if *comp != 0 {
                        return Err(Error::Data);
                    }
                    self.seq = Lzma2Seq::Control;
                }
                Lzma2Seq::Copy(left) => {
                    let n = (input.len() - *in_pos)
                        .min(*left)
                        .min(dict.limit - dict.pos);
                    let end = dict.pos + n;
                    if end > dict.buf.len() {
                        dict.buf.resize(end, 0);
                    }
                    dict.buf[dict.pos..end].copy_from_slice(&input[*in_pos..*in_pos + n]);
                    *in_pos += n;
                    *left -= n;
                    dict.pos = end;
                    dict.update_full();
                    if *left != 0 {
                        return Ok(Status::Ok);
                    }
                    self.seq = Lzma2Seq::Control;
                }
            }
        }
        Ok(Status::Ok)
    }
}

enum InnerDecoder {
    Lzma1(Lzma1Decoder),
    Lzma2(Lzma2Decoder),
}

struct LzDecoder {
    dict: Dictionary,
    inner: InnerDecoder,
}

impl Code for LzDecoder {
    fn code(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        output: &mut [u8],
        out_pos: &mut usize,
        _action: Action,
    ) -> Result<Status, Error> {
        loop {
            if self.dict.pos == self.dict.size {
                self.dict.pos = REPEAT_MAX;
                self.dict.wrapped = true;
                self.dict
                    .buf
                    .copy_within(self.dict.size - REPEAT_MAX..self.dict.size, 0);
            }
            let start = self.dict.pos;
            self.dict.limit = start + (output.len() - *out_pos).min(self.dict.size - start);
            let res = match &mut self.inner {
                InnerDecoder::Lzma1(d) => d.decode(&mut self.dict, input, in_pos),
                InnerDecoder::Lzma2(d) => d.decode(&mut self.dict, input, in_pos),
            };
            let wrote = self.dict.pos - start;
            output[*out_pos..*out_pos + wrote]
                .copy_from_slice(&self.dict.buf[start..self.dict.pos]);
            *out_pos += wrote;
            let more = res == Ok(Status::Ok) && *out_pos < output.len();
            if self.dict.need_reset {
                self.dict.reset();
                if !more {
                    return res;
                }
            } else if !more || self.dict.pos != self.dict.size {
                return res;
            }
        }
    }
}

pub(crate) fn lzma1_decoder(
    options: &LzmaOptions,
    uncompressed_size: Option<u64>,
    allow_end_marker: bool,
) -> Result<Coder, Error> {
    if !is_lclppb_valid(options.lc, options.lp, options.pb) {
        return Err(Error::Program);
    }
    let mut dec = Lzma1Decoder::new();
    dec.reset(options.lc, options.lp, options.pb);
    dec.uncompressed_size = uncompressed_size.filter(|&s| s != u64::MAX);
    dec.allow_end_marker = allow_end_marker;
    Ok(Box::new(LzDecoder {
        dict: Dictionary::new(options.dict_size)?,
        inner: InnerDecoder::Lzma1(dec),
    }))
}

pub(crate) fn lzma2_decoder(options: &LzmaOptions) -> Result<Coder, Error> {
    Ok(Box::new(LzDecoder {
        dict: Dictionary::new(options.dict_size)?,
        inner: InnerDecoder::Lzma2(Lzma2Decoder::new(false)),
    }))
}

pub(crate) fn lzma2_decoder_primed(options: &LzmaOptions, window: &[u8]) -> Result<Coder, Error> {
    let mut dict = Dictionary::new(options.dict_size)?;
    let kept = &window[window.len().saturating_sub(dict.size - REPEAT_AREA)..];
    dict.buf.extend_from_slice(kept);
    dict.pos += kept.len();
    dict.limit = dict.pos;
    dict.full = kept.len();
    Ok(Box::new(LzDecoder {
        dict,
        inner: InnerDecoder::Lzma2(Lzma2Decoder::new(true)),
    }))
}

pub(crate) const fn lzma1_decoder_memusage(options: &LzmaOptions) -> Option<u64> {
    if is_lclppb_valid(options.lc, options.lp, options.pb) {
        Some(28352 + 4288 + options.dict_size as u64 + REPEAT_AREA as u64)
    } else {
        None
    }
}

pub const fn lzma2_decoder_memusage(options: &LzmaOptions) -> u64 {
    184 + 28352 + 4288 + options.dict_size as u64 + REPEAT_AREA as u64
}
