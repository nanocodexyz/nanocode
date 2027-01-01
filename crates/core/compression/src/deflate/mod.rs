#![allow(clippy::needless_range_loop, clippy::too_many_arguments)]

mod compress;
mod trees;

use alloc::{boxed::Box, vec, vec::Vec};

use crate::checksum::{adler32, crc32};
use compress::run_compress;
use trees::{
    BitWriter, DISTANCE_CODES, END_BLOCK, HEAP_SIZE, LITERAL_CODES, LITERALS, Node, STD_MAX_MATCH,
    STD_MIN_MATCH, distance_code, flush_block, length_code,
};

const HASH_SIZE: usize = 1 << 15;
pub(super) const MIN_LOOKAHEAD: usize = STD_MAX_MATCH + STD_MIN_MATCH + 1;
const GZIP_OS: u8 = if cfg!(windows) {
    10
} else if cfg!(target_os = "macos") {
    19
} else {
    3
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeflateFlush {
    NoFlush,
    PartialFlush,
    SyncFlush,
    FullFlush,
    Finish,
    Block,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    Default,
    Filtered,
    HuffmanOnly,
    Rle,
    Fixed,
}

impl TryFrom<i32> for Strategy {
    type Error = DeflateError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Default),
            1 => Ok(Self::Filtered),
            2 => Ok(Self::HuffmanOnly),
            3 => Ok(Self::Rle),
            4 => Ok(Self::Fixed),
            _ => Err(DeflateError::Stream),
        }
    }
}

impl Strategy {
    const fn is_fast(self) -> bool {
        matches!(self, Self::HuffmanOnly | Self::Rle | Self::Fixed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeflateConfig {
    pub level: i32,
    pub window_bits: i32,
    pub mem_level: i32,
    pub strategy: Strategy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeflateStatus {
    Ok,
    StreamEnd,
    BufError,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeflateError {
    Stream,
    Data,
    Memory,
}

impl DeflateError {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stream => "stream error",
            Self::Data => "data error",
            Self::Memory => "insufficient memory",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Init,
    Gzip,
    Busy,
    Finish,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Wrapper {
    Raw,
    Zlib,
    Gzip,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FlushRank {
    Initial,
    Incomplete,
    NoFlush,
    Block,
    PartialFlush,
    SyncFlush,
    FullFlush,
    Finish,
}

impl FlushRank {
    const fn of(flush: DeflateFlush) -> Self {
        match flush {
            DeflateFlush::NoFlush => Self::NoFlush,
            DeflateFlush::Block => Self::Block,
            DeflateFlush::PartialFlush => Self::PartialFlush,
            DeflateFlush::SyncFlush => Self::SyncFlush,
            DeflateFlush::FullFlush => Self::FullFlush,
            DeflateFlush::Finish => Self::Finish,
        }
    }
}

pub(super) enum BlockState {
    NeedMore,
    BlockDone,
    FinishStarted,
    FinishDone,
}

pub(super) struct Io<'a> {
    input: &'a [u8],
    consumed: usize,
    output: &'a mut [u8],
    produced: usize,
}

impl<'a> Io<'a> {
    pub(super) const fn in_avail(&self) -> usize {
        self.input.len() - self.consumed
    }

    pub(super) const fn out_avail(&self) -> usize {
        self.output.len() - self.produced
    }
}

#[derive(Clone)]
pub(super) struct State {
    status: Status,
    prev_flush: FlushRank,
    wrapper: Wrapper,
    trailer_written: bool,
    pub(super) strategy: Strategy,
    pub(super) level: u8,
    pub(super) match_available: bool,
    pub(super) match_start: u16,
    pub(super) prev_match: u16,
    pub(super) prev_length: u16,
    pub(super) strstart: usize,
    pub(super) window: Vec<u8>,
    pub(super) window_size: usize,
    pub(super) lookahead: usize,
    pub(super) prev: Vec<u16>,
    pub(super) head: Box<[u16; HASH_SIZE]>,
    pub(super) block_start: isize,
    symbols: Vec<(u16, u8)>,
    symbol_cap: usize,
    bits: BitWriter,
    pub(super) insert: usize,
    checksum: u32,
    total_in: u64,
    total_out: u64,
    ltree: [Node; HEAP_SIZE],
    dtree: [Node; 2 * DISTANCE_CODES + 1],
}

fn check_level(level: i32) -> Result<u8, DeflateError> {
    let level = if level == -1 { 6 } else { level };
    if !(0..=9).contains(&level) {
        return Err(DeflateError::Stream);
    }
    Ok(level as u8)
}

impl State {
    fn new(config: DeflateConfig) -> Result<Self, DeflateError> {
        let level = check_level(config.level)?;
        let (wrapper, wb) = if config.window_bits < 0 {
            if config.window_bits < -15 {
                return Err(DeflateError::Stream);
            }
            (Wrapper::Raw, -config.window_bits)
        } else if config.window_bits > 15 {
            (Wrapper::Gzip, config.window_bits - 16)
        } else {
            (Wrapper::Zlib, config.window_bits)
        };
        if !(1..=9).contains(&config.mem_level)
            || !(8..=15).contains(&wb)
            || (wb == 8 && wrapper != Wrapper::Zlib)
        {
            return Err(DeflateError::Stream);
        }
        let wb = if wb == 8 { 9 } else { wb } as u32;
        let window_size = 1usize << wb;
        let symbol_cap = 1usize << (config.mem_level + 6);
        let mut s = Self {
            status: Status::Init,
            prev_flush: FlushRank::Initial,
            wrapper,
            trailer_written: false,
            strategy: config.strategy,
            level,
            match_available: false,
            match_start: 0,
            prev_match: 0,
            prev_length: 0,
            strstart: 0,
            window: vec![0; 2 * window_size],
            window_size,
            lookahead: 0,
            prev: vec![0; window_size],
            head: vec![0u16; HASH_SIZE].into_boxed_slice().try_into().unwrap(),
            block_start: 0,
            symbols: Vec::with_capacity(symbol_cap),
            symbol_cap,
            bits: BitWriter::new(symbol_cap * 4),
            insert: 0,
            checksum: 1,
            total_in: 0,
            total_out: 0,
            ltree: [Node::default(); HEAP_SIZE],
            dtree: [Node::default(); 2 * DISTANCE_CODES + 1],
        };
        s.reset_inner();
        Ok(s)
    }

    fn restart(&mut self, level: u8) {
        self.trailer_written = false;
        self.level = level;
        self.match_available = false;
        self.match_start = 0;
        self.prev_match = 0;
        self.prev_length = 0;
        self.strstart = 0;
        self.window.fill(0);
        self.lookahead = 0;
        self.prev.fill(0);
        self.block_start = 0;
        self.bits.clear();
        self.insert = 0;
        self.total_in = 0;
        self.total_out = 0;
        self.reset_inner();
    }

    fn reset_inner(&mut self) {
        self.status = match self.wrapper {
            Wrapper::Gzip => Status::Gzip,
            Wrapper::Raw | Wrapper::Zlib => Status::Init,
        };
        self.checksum = match self.wrapper {
            Wrapper::Gzip => 0,
            Wrapper::Raw | Wrapper::Zlib => 1,
        };
        self.prev_flush = FlushRank::Initial;
        self.head.fill(0);
        self.init_block();
    }

    fn init_block(&mut self) {
        for n in &mut self.ltree[..LITERAL_CODES] {
            n.fc = 0;
        }
        for n in &mut self.dtree[..DISTANCE_CODES] {
            n.fc = 0;
        }
        self.ltree[END_BLOCK].fc = 1;
        self.symbols.clear();
    }

    pub(super) const fn max_dist(&self) -> usize {
        self.window_size - MIN_LOOKAHEAD
    }

    pub(super) const fn within_dist(&self, head: usize) -> bool {
        head < self.strstart && self.strstart - head <= self.max_dist()
    }

    pub(super) fn flush_pending(&mut self, io: &mut Io) {
        self.bits.flush_bits();
        let len = self.bits.pending_len().min(io.out_avail());
        if len == 0 {
            return;
        }
        io.output[io.produced..io.produced + len]
            .copy_from_slice(&self.bits.pending_bytes()[..len]);
        io.produced += len;
        self.total_out += len as u64;
        self.bits.advance(len);
    }

    pub(super) fn read_into_window(&mut self, io: &mut Io, offset: usize, size: usize) -> usize {
        let len = io.in_avail().min(size);
        if len == 0 {
            return 0;
        }
        let data = &io.input[io.consumed..io.consumed + len];
        io.consumed += len;
        self.window[offset..offset + len].copy_from_slice(data);
        match self.wrapper {
            Wrapper::Gzip => self.checksum = crc32(self.checksum, data),
            Wrapper::Zlib => self.checksum = adler32(self.checksum, data),
            Wrapper::Raw => {}
        }
        self.total_in += len as u64;
        len
    }

    pub(super) fn tally_literal(&mut self, byte: u8) -> bool {
        self.symbols.push((0, byte));
        self.ltree[usize::from(byte)].fc += 1;
        self.symbols.len() + 1 >= self.symbol_cap
    }

    pub(super) fn tally_distance(&mut self, distance: usize, length: usize) -> bool {
        let lc = length as u8;
        self.symbols.push((distance as u16, lc));
        self.ltree[length_code(lc) + LITERALS + 1].fc += 1;
        self.dtree[distance_code(distance - 1)].fc += 1;
        self.symbols.len() + 1 >= self.symbol_cap
    }

    pub(super) fn flush_block_only(&mut self, io: &mut Io, last: bool) {
        let stored_len = (self.strstart as isize - self.block_start) as usize;
        let stored = usize::try_from(self.block_start)
            .ok()
            .map(|off| &self.window[off..off + stored_len]);
        flush_block(
            &mut self.bits,
            &self.symbols,
            &mut self.ltree,
            &mut self.dtree,
            stored,
            stored_len,
            self.level,
            self.strategy,
            last,
        );
        self.init_block();
        self.block_start = self.strstart as isize;
        self.flush_pending(io);
    }

    pub(super) fn flush_block_or_stop(&mut self, io: &mut Io, last: bool) -> Option<BlockState> {
        self.flush_block_only(io, last);
        if io.out_avail() != 0 {
            return None;
        }
        Some(if last {
            BlockState::FinishStarted
        } else {
            BlockState::NeedMore
        })
    }

    pub(super) fn finish_block(&mut self, io: &mut Io, flush: DeflateFlush) -> BlockState {
        if flush == DeflateFlush::Finish {
            return self
                .flush_block_or_stop(io, true)
                .unwrap_or(BlockState::FinishDone);
        }
        if !self.symbols.is_empty()
            && let Some(stop) = self.flush_block_or_stop(io, false)
        {
            return stop;
        }
        BlockState::BlockDone
    }

    fn set_dictionary(&mut self, mut dictionary: &[u8]) -> Result<(), DeflateError> {
        let active = !self.trailer_written;
        let rejected = match self.wrapper {
            Wrapper::Gzip => active,
            Wrapper::Zlib => active && self.status != Status::Init,
            Wrapper::Raw => false,
        };
        if rejected || self.lookahead != 0 {
            return Err(DeflateError::Stream);
        }
        if active && self.wrapper == Wrapper::Zlib {
            self.checksum = adler32(self.checksum, dictionary);
        }
        let saved_wrapper = core::mem::replace(&mut self.wrapper, Wrapper::Raw);
        if dictionary.len() >= self.window.len() {
            if saved_wrapper == Wrapper::Raw {
                self.head.fill(0);
                self.strstart = 0;
                self.block_start = 0;
                self.insert = 0;
            }
            dictionary = &dictionary[dictionary.len() - self.window_size..];
        }
        let mut out = [];
        let mut io = Io {
            input: dictionary,
            consumed: 0,
            output: &mut out,
            produced: 0,
        };
        self.fill_window(&mut io);
        while self.lookahead >= STD_MIN_MATCH {
            let count = self.lookahead - (STD_MIN_MATCH - 1);
            self.insert_many(self.strstart, count);
            self.strstart += count;
            self.lookahead = STD_MIN_MATCH - 1;
            self.fill_window(&mut io);
        }
        self.strstart += self.lookahead;
        self.block_start = self.strstart as isize;
        self.insert = self.lookahead;
        self.lookahead = 0;
        self.prev_length = 0;
        self.match_available = false;
        self.wrapper = saved_wrapper;
        Ok(())
    }

    fn write_header(&mut self, io: &mut Io) -> Option<DeflateStatus> {
        if self.status == Status::Init && self.wrapper == Wrapper::Raw {
            self.status = Status::Busy;
        }
        match self.status {
            Status::Init => {
                let wb = (self.window_size.trailing_zeros() - 8) as u16;
                let lf = if self.strategy.is_fast() || self.level < 2 {
                    0
                } else if self.level < 6 {
                    1
                } else if self.level == 6 {
                    2
                } else {
                    3
                };
                let fdict = if self.strstart == 0 { 0 } else { 0x20 };
                let mut hdr = ((8 + (wb << 4)) << 8) | (lf << 6) | fdict;
                hdr += 31 - (hdr % 31);
                self.bits.extend(&hdr.to_be_bytes());
                if self.strstart != 0 {
                    let c = self.checksum;
                    self.bits.extend(&c.to_be_bytes());
                }
                self.checksum = 1;
            }
            Status::Gzip => {
                self.checksum = 0;
                let xfl = if self.level == 9 {
                    2
                } else if self.strategy.is_fast() || self.level < 2 {
                    4
                } else {
                    0
                };
                self.bits
                    .extend(&[0x1F, 0x8B, 8, 0, 0, 0, 0, 0, xfl, GZIP_OS]);
            }
            Status::Busy | Status::Finish => return None,
        }
        self.status = Status::Busy;
        self.flush_pending(io);
        if self.bits.pending_len() != 0 {
            self.prev_flush = FlushRank::Incomplete;
            return Some(DeflateStatus::Ok);
        }
        None
    }
}

#[derive(Clone)]
pub struct Deflate {
    state: State,
}

impl Deflate {
    pub fn new(config: DeflateConfig) -> Result<Self, DeflateError> {
        Ok(Self {
            state: State::new(config)?,
        })
    }

    pub fn deflate(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: DeflateFlush,
    ) -> Result<DeflateStatus, DeflateError> {
        let state = &mut self.state;
        let mut io = Io {
            input,
            consumed: 0,
            output,
            produced: 0,
        };
        if state.status == Status::Finish && flush != DeflateFlush::Finish {
            return Err(DeflateError::Stream);
        }
        if io.out_avail() == 0 {
            return Ok(DeflateStatus::BufError);
        }
        let prev_flush = state.prev_flush;
        state.prev_flush = FlushRank::of(flush);
        if state.bits.pending_len() != 0 {
            state.flush_pending(&mut io);
            if io.out_avail() == 0 {
                state.prev_flush = FlushRank::Incomplete;
                return Ok(DeflateStatus::Ok);
            }
        } else if io.in_avail() == 0
            && FlushRank::of(flush) <= prev_flush
            && flush != DeflateFlush::Finish
        {
            return Ok(DeflateStatus::BufError);
        }
        if state.status == Status::Finish && io.in_avail() != 0 {
            return Ok(DeflateStatus::BufError);
        }
        if let Some(st) = state.write_header(&mut io) {
            return Ok(st);
        }
        if io.in_avail() != 0
            || state.lookahead != 0
            || (flush != DeflateFlush::NoFlush && state.status != Status::Finish)
        {
            let bs = run_compress(state, &mut io, flush);
            if matches!(bs, BlockState::FinishStarted | BlockState::FinishDone) {
                state.status = Status::Finish;
            }
            match bs {
                BlockState::NeedMore | BlockState::FinishStarted => {
                    if io.out_avail() == 0 {
                        state.prev_flush = FlushRank::Incomplete;
                    }
                    return Ok(DeflateStatus::Ok);
                }
                BlockState::BlockDone => {
                    match flush {
                        DeflateFlush::PartialFlush => state.bits.align_empty_static(),
                        DeflateFlush::SyncFlush => state.bits.stored_block(&[], false),
                        DeflateFlush::FullFlush => {
                            state.bits.stored_block(&[], false);
                            state.head.fill(0);
                            if state.lookahead == 0 {
                                state.strstart = 0;
                                state.block_start = 0;
                                state.insert = 0;
                            }
                        }
                        DeflateFlush::Block | DeflateFlush::NoFlush | DeflateFlush::Finish => {}
                    }
                    state.flush_pending(&mut io);
                    if io.out_avail() == 0 {
                        state.prev_flush = FlushRank::Incomplete;
                        return Ok(DeflateStatus::Ok);
                    }
                }
                BlockState::FinishDone => {}
            }
        }
        if flush != DeflateFlush::Finish {
            return Ok(DeflateStatus::Ok);
        }
        if !state.trailer_written {
            match state.wrapper {
                Wrapper::Gzip => {
                    let c = state.checksum;
                    let sz = state.total_in as u32;
                    state.bits.extend(&c.to_le_bytes());
                    state.bits.extend(&sz.to_le_bytes());
                }
                Wrapper::Zlib => {
                    let c = state.checksum;
                    state.bits.extend(&c.to_be_bytes());
                }
                Wrapper::Raw => {}
            }
            state.trailer_written = true;
        }
        state.flush_pending(&mut io);
        if state.bits.pending_len() == 0 {
            Ok(DeflateStatus::StreamEnd)
        } else {
            Ok(DeflateStatus::Ok)
        }
    }

    pub fn reset(&mut self, level: i32) -> Result<(), DeflateError> {
        self.state.restart(check_level(level)?);
        Ok(())
    }

    pub fn set_dictionary(&mut self, dictionary: &[u8]) -> Result<(), DeflateError> {
        self.state.set_dictionary(dictionary)
    }

    pub const fn total_in(&self) -> u64 {
        self.state.total_in
    }

    pub const fn total_out(&self) -> u64 {
        self.state.total_out
    }
}
