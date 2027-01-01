use super::stream::{LzmaOptions, MatchFinder, Mode};

pub(crate) const DICT_SIZE_MIN: u32 = 4096;
pub(crate) const STATES: usize = 12;
pub(crate) const POSITION_STATES_MAX: usize = 16;
pub(crate) const LITERAL_CODER_SIZE: usize = 0x300;
pub(crate) const MATCH_LEN_MIN: usize = 2;
pub(crate) const LEN_LOW_BITS: u32 = 3;
pub(crate) const LEN_MID_BITS: u32 = 3;
pub(crate) const LEN_HIGH_BITS: u32 = 8;
pub(crate) const LEN_LOW_SYMBOLS: usize = 8;
pub(crate) const LEN_MID_SYMBOLS: usize = 8;
pub(crate) const LEN_HIGH_SYMBOLS: usize = 256;
pub(crate) const LEN_SYMBOLS: usize = LEN_LOW_SYMBOLS + LEN_MID_SYMBOLS + LEN_HIGH_SYMBOLS;
pub(crate) const MATCH_LEN_MAX: usize = MATCH_LEN_MIN + LEN_SYMBOLS - 1;
pub(crate) const DIST_STATES: usize = 4;
pub(crate) const DIST_SLOT_BITS: u32 = 6;
pub(crate) const DIST_SLOTS: usize = 64;
pub(crate) const DIST_MODEL_START: u32 = 4;
pub(crate) const DIST_MODEL_END: u32 = 14;
pub(crate) const FULL_DISTANCES: usize = 128;
pub(crate) const ALIGN_BITS: u32 = 4;
pub(crate) const ALIGN_SIZE: usize = 16;
pub(crate) const ALIGN_MASK: u32 = 15;
pub(crate) const REPS: usize = 4;
pub(crate) const RANGE_SHIFT_BITS: u32 = 8;
pub(crate) const RANGE_TOP_VALUE: u32 = 1 << 24;
pub(crate) const BIT_MODEL_TOTAL_BITS: u32 = 11;
pub(crate) const BIT_MODEL_TOTAL: u32 = 1 << 11;
pub(crate) const MOVE_BITS: u32 = 5;
pub(crate) const PROBABILITY_INITIAL: u16 = 1024;
pub(crate) const END_MARKER_DISTANCE: u32 = u32::MAX;

pub(crate) const LITERAL: usize = 0;
pub(crate) const IS_MATCH: usize = LITERAL_CODER_SIZE * 16;
pub(crate) const IS_REP: usize = IS_MATCH + STATES * POSITION_STATES_MAX;
pub(crate) const IS_REP0: usize = IS_REP + STATES;
pub(crate) const IS_REP1: usize = IS_REP0 + STATES;
pub(crate) const IS_REP2: usize = IS_REP1 + STATES;
pub(crate) const IS_REP0_LONG: usize = IS_REP2 + STATES;
pub(crate) const DIST_SLOT: usize = IS_REP0_LONG + STATES * POSITION_STATES_MAX;
pub(crate) const DIST_SPECIAL: usize = DIST_SLOT + DIST_STATES * DIST_SLOTS;
pub(crate) const DIST_ALIGN: usize = DIST_SPECIAL + FULL_DISTANCES - DIST_MODEL_END as usize;
pub(crate) const MATCH_LEN: usize = DIST_ALIGN + ALIGN_SIZE;
pub(crate) const REP_LEN: usize = MATCH_LEN + LEN_PROBABILITIES;
pub(crate) const PROBABILITIES: usize = REP_LEN + LEN_PROBABILITIES;
pub(crate) const LEN_CHOICE: usize = 0;
pub(crate) const LEN_CHOICE2: usize = 1;
pub(crate) const LEN_LOW: usize = 2;
pub(crate) const LEN_MID: usize = LEN_LOW + POSITION_STATES_MAX * LEN_LOW_SYMBOLS;
pub(crate) const LEN_HIGH: usize = LEN_MID + POSITION_STATES_MAX * LEN_MID_SYMBOLS;
pub(crate) const LEN_PROBABILITIES: usize = LEN_HIGH + LEN_HIGH_SYMBOLS;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LengthKind {
    Match,
    Rep,
}

impl LengthKind {
    pub(crate) const fn base(self) -> usize {
        match self {
            Self::Match => MATCH_LEN,
            Self::Rep => REP_LEN,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct State(u8);

impl State {
    pub(crate) const INITIAL: Self = Self(0);

    pub(crate) const fn index(self) -> usize {
        self.0 as usize
    }

    pub(crate) const fn is_literal(self) -> bool {
        self.0 < 7
    }

    pub(crate) const fn after_literal(self) -> Self {
        Self(if self.0 < 4 {
            0
        } else if self.0 < 10 {
            self.0 - 3
        } else {
            self.0 - 6
        })
    }

    pub(crate) const fn after_match(self) -> Self {
        Self(if self.0 < 7 { 7 } else { 10 })
    }

    pub(crate) const fn after_long_rep(self) -> Self {
        Self(if self.0 < 7 { 8 } else { 11 })
    }

    pub(crate) const fn after_short_rep(self) -> Self {
        Self(if self.0 < 7 { 9 } else { 11 })
    }
}

pub(crate) const fn is_match_idx(state: State, ps: usize) -> usize {
    IS_MATCH + state.index() * POSITION_STATES_MAX + ps
}

pub(crate) const fn is_rep0_long_idx(state: State, ps: usize) -> usize {
    IS_REP0_LONG + state.index() * POSITION_STATES_MAX + ps
}

pub(crate) const fn dist_slot_base(ds: usize) -> usize {
    DIST_SLOT + ds * DIST_SLOTS
}

pub(crate) const fn dist_special_base(base: u32, slot: u32) -> usize {
    DIST_SPECIAL + base as usize - slot as usize - 1
}

pub(crate) const fn dist_footer(slot: u32) -> (u32, u32) {
    let bits = (slot >> 1) - 1;
    (bits, (2 | (slot & 1)) << bits)
}

pub(crate) const fn literal_mask(lc: u32, lp: u32) -> u32 {
    (0x100 << lp) - (0x100 >> lc)
}

pub(crate) const fn literal_subcoder_offset(lc: u32, mask: u32, pos: u32, prev: u8) -> usize {
    (3 * ((((pos << 8) + prev as u32) & mask) << lc)) as usize
}

pub(crate) const fn dist_state(len: u32) -> usize {
    let s = len as usize - MATCH_LEN_MIN;
    if s < DIST_STATES - 1 {
        s
    } else {
        DIST_STATES - 1
    }
}

pub(crate) const fn is_lclppb_valid(lc: u32, lp: u32, pb: u32) -> bool {
    lc + lp <= 4 && pb <= 4
}

pub(crate) const fn decode_lclppb(byte: u8) -> Option<(u32, u32, u32)> {
    if byte > 224 {
        return None;
    }
    let b = byte as u32;
    let pb = b / 45;
    let rest = b - pb * 45;
    let lp = rest / 9;
    let lc = rest - lp * 9;
    if lc + lp > 4 {
        None
    } else {
        Some((lc, lp, pb))
    }
}

pub(crate) const fn encode_lclppb(o: &LzmaOptions) -> Option<u8> {
    if is_lclppb_valid(o.lc, o.lp, o.pb) {
        Some(((o.pb * 5 + o.lp) * 9 + o.lc) as u8)
    } else {
        None
    }
}

pub(crate) const fn decoder_options(dict_size: u32, lc: u32, lp: u32, pb: u32) -> LzmaOptions {
    LzmaOptions {
        dict_size,
        lc,
        lp,
        pb,
        mode: Mode::Normal,
        nice_len: 64,
        match_finder: MatchFinder::BinaryTree4,
        depth: 0,
    }
}

pub(crate) const fn round_dict_size(dict_size: u32) -> u32 {
    let mut r = dict_size.wrapping_sub(1);
    r |= r >> 2;
    r |= r >> 3;
    r |= r >> 4;
    r |= r >> 8;
    r |= r >> 16;
    r
}
