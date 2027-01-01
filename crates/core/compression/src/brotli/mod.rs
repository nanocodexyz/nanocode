use alloc::vec::Vec;
use core::fmt;

mod decode;
mod dictionary;
mod prefix;

use decode::{BlockState, CATEGORIES, CommandStep};
use prefix::Entry;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    NeedsInput,
    NeedsOutput,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub consumed: usize,
    pub written: usize,
    pub status: Status,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    InvalidWindowBits,
    ExuberantNibble,
    ReservedBitSet,
    ExuberantMetadataByte,
    PaddingBitsNotZero,
    SimpleCodeSymbolTooLarge,
    SimpleCodeDuplicateSymbol,
    InvalidCodeLengthCode,
    InvalidPrefixCode,
    InvalidContextMapRepeat,
    MetaBlockLengthExceeded,
    LiteralBlockLengthExceeded,
    InvalidDistance,
    InvalidDictionaryReference,
    InvalidTransform,
}

impl DecodeError {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidWindowBits => "invalid window bits",
            Self::ExuberantNibble => "meta-block length has a zero last nibble",
            Self::ReservedBitSet => "reserved bit set",
            Self::ExuberantMetadataByte => "metadata length has a zero last byte",
            Self::PaddingBitsNotZero => "padding bits not zero",
            Self::SimpleCodeSymbolTooLarge => "simple prefix code symbol outside the alphabet",
            Self::SimpleCodeDuplicateSymbol => "simple prefix code repeats a symbol",
            Self::InvalidCodeLengthCode => "code length code is not complete",
            Self::InvalidPrefixCode => "prefix code is not complete",
            Self::InvalidContextMapRepeat => "context map run exceeds the map",
            Self::MetaBlockLengthExceeded => "commands exceed the meta-block length",
            Self::LiteralBlockLengthExceeded => "literals exceed the literal block length",
            Self::InvalidDistance => "invalid distance",
            Self::InvalidDictionaryReference => "dictionary reference with an invalid length",
            Self::InvalidTransform => "invalid dictionary transform",
        }
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

pub(super) const fn low_mask(bits: u32) -> u64 {
    if bits >= u64::BITS {
        u64::MAX
    } else {
        (1 << bits) - 1
    }
}

pub(super) struct Bits<'a> {
    pub(super) value: u64,
    pub(super) count: u32,
    input: &'a [u8],
    position: usize,
}

impl<'a> Bits<'a> {
    #[inline(always)]
    pub(super) const fn has(&self, needed: u32) -> bool {
        let rem = self.input.len() - self.position;
        rem >= 8 || self.count as usize + rem * 8 >= needed as usize
    }

    #[inline(always)]
    pub(super) fn refill(&mut self) {
        if self.count > 56 {
            return;
        }
        if let Some(chunk) = self.input.get(self.position..self.position + 8) {
            self.value |= u64::from_le_bytes(chunk.try_into().unwrap()) << self.count;
            let bytes = (63 - self.count) / 8;
            self.position += bytes as usize;
            self.count += bytes * 8;
        } else {
            while self.count <= 56 && self.position < self.input.len() {
                self.value |= u64::from(self.input[self.position]) << self.count;
                self.position += 1;
                self.count += 8;
            }
        }
    }

    #[inline(always)]
    pub(super) const fn peek(&self, bits: u32) -> u32 {
        (self.value & low_mask(bits)) as u32
    }

    #[inline(always)]
    pub(super) fn consume(&mut self, bits: u32) {
        self.value >>= bits;
        self.count -= bits;
    }

    #[inline(always)]
    pub(super) fn read(&mut self, bits: u32) -> u32 {
        if self.count < bits {
            self.refill();
        }
        let v = self.peek(bits);
        self.consume(bits);
        v
    }

    pub(super) fn try_read(&mut self, bits: u32) -> Option<u32> {
        if self.count < bits {
            self.refill();
            if self.count < bits {
                return None;
            }
        }
        Some(self.read(bits))
    }

    fn unload(&mut self) {
        let bytes = (self.count / 8).min(self.position as u32);
        self.position -= bytes as usize;
        self.count -= bytes * 8;
        self.value &= low_mask(self.count);
    }

    pub(super) fn align(&mut self) -> u32 {
        let pad = self.count % 8;
        let bits = self.peek(pad);
        self.consume(pad);
        bits
    }

    fn copy_or_skip(&mut self, mut target: Option<&mut [u8]>, count: usize) -> usize {
        let mut done = 0;
        while done < count && self.count != 0 {
            if let Some(ref mut dst) = target {
                dst[done] = self.peek(8) as u8;
            }
            self.consume(8);
            done += 1;
        }
        let direct = (count - done).min(self.input.len() - self.position);
        if let Some(dst) = target {
            dst[done..done + direct]
                .copy_from_slice(&self.input[self.position..self.position + direct]);
        }
        self.position += direct;
        if self.count == 0 {
            self.value = 0;
        }
        done + direct
    }
}

pub(super) struct Window {
    pub(super) buffer: Vec<u8>,
    pub(super) position: usize,
    pub(super) size_max: usize,
    flushed: usize,
    wrapped: bool,
}

impl Window {
    const fn new() -> Self {
        Self {
            buffer: Vec::new(),
            position: 0,
            size_max: 0,
            flushed: 0,
            wrapped: false,
        }
    }

    #[inline(always)]
    pub(super) const fn is_full(&self) -> bool {
        self.size_max != 0 && self.position == self.size_max
    }

    #[inline(always)]
    pub(super) fn reserve(&mut self) -> bool {
        if self.position < self.buffer.len() {
            return true;
        }
        if self.buffer.len() == self.size_max {
            return false;
        }
        self.buffer
            .resize((self.buffer.len() * 2).min(self.size_max), 0);
        true
    }

    #[inline(always)]
    pub(super) fn max_distance(&self) -> usize {
        let limit = self.size_max - 16;
        if self.wrapped {
            limit
        } else {
            self.position.min(limit)
        }
    }

    fn flush(&mut self, output: &mut [u8]) -> usize {
        let count = (self.position - self.flushed).min(output.len());
        output[..count].copy_from_slice(&self.buffer[self.flushed..self.flushed + count]);
        self.flushed += count;
        count
    }

    #[inline(always)]
    pub(super) fn copy(&mut self, distance: usize, length: usize) -> usize {
        let size = self.buffer.len();
        let count = length.min(size - self.position);
        let (mut src, mut dst, mut left) = (
            self.position.wrapping_sub(distance) & (size - 1),
            self.position,
            count,
        );
        while left > 0 {
            let chunk = if src > dst {
                let c = left.min(size - src);
                self.buffer.copy_within(src..src + c, dst);
                src = (src + c) & (size - 1);
                c
            } else {
                let c = left.min(dst - src);
                self.buffer.copy_within(src..src + c, dst);
                c
            };
            dst += chunk;
            left -= chunk;
        }
        self.position += count;
        count
    }
}

#[derive(Clone, Copy)]
enum Phase {
    StreamHeader,
    MetaBlockHeader,
    Metadata,
    Uncompressed,
    Commands(CommandStep),
    MetaBlockEnd,
    Flush,
    Done,
    Failed(DecodeError),
}

enum Flow {
    Continue,
    NeedsInput,
    NeedsOutput,
    Done,
}

struct Group {
    tables: Vec<Entry>,
    offsets: Vec<u32>,
}

impl Group {
    const fn new() -> Self {
        Self {
            tables: Vec::new(),
            offsets: Vec::new(),
        }
    }
}

pub struct Decoder {
    phase: Phase,
    bit_val: u64,
    bit_cnt: u32,
    hdr_buf: Vec<u8>,
    window: Window,
    window_size: usize,
    remaining: i32,
    is_last: bool,
    distances: [u32; 4],
    distance_index: usize,
    blocks: [BlockState; CATEGORIES],
    block_tables: Vec<Entry>,
    context_modes: Vec<u8>,
    literal_map: Vec<u8>,
    distance_map: Vec<u8>,
    trees: [Group; CATEGORIES],
    postfix_bits: u32,
    direct_codes: u32,
    literal_mode: usize,
    literal_tree: Option<usize>,
    literal_context_trees: [u32; 64],
    word: [u8; 38],
    word_len: u8,
    command_tree: usize,
    distance_map_offset: usize,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub const fn new() -> Self {
        Self {
            phase: Phase::StreamHeader,
            bit_val: 0,
            bit_cnt: 0,
            hdr_buf: Vec::new(),
            window: Window::new(),
            window_size: 0,
            remaining: 0,
            is_last: false,
            distances: [16, 15, 11, 4],
            distance_index: 0,
            blocks: [BlockState::new(); CATEGORIES],
            block_tables: Vec::new(),
            context_modes: Vec::new(),
            literal_map: Vec::new(),
            distance_map: Vec::new(),
            trees: [Group::new(), Group::new(), Group::new()],
            postfix_bits: 0,
            direct_codes: 0,
            literal_mode: 0,
            literal_tree: None,
            literal_context_trees: [0; 64],
            word: [0; 38],
            word_len: 0,
            command_tree: 0,
            distance_map_offset: 0,
        }
    }

    pub fn decompress(&mut self, input: &[u8], output: &mut [u8]) -> Result<Progress, DecodeError> {
        if let Phase::Failed(error) = self.phase {
            return Err(error);
        }
        let mut bits = Bits {
            value: self.bit_val,
            count: self.bit_cnt,
            input,
            position: 0,
        };
        let mut written = 0;
        let result = loop {
            match self.step(&mut bits, output, &mut written) {
                Ok(Flow::Continue) => {}
                Ok(Flow::NeedsInput) => {
                    if self.remaining < 0 {
                        break Err(DecodeError::MetaBlockLengthExceeded);
                    }
                    written += self.window.flush(&mut output[written..]);
                    while bits.position < bits.input.len() {
                        bits.value |= u64::from(bits.input[bits.position]) << bits.count;
                        bits.position += 1;
                        bits.count += 8;
                    }
                    break Ok(Status::NeedsInput);
                }
                Ok(Flow::NeedsOutput) => {
                    bits.unload();
                    break Ok(Status::NeedsOutput);
                }
                Ok(Flow::Done) => break Ok(Status::Done),
                Err(error) => break Err(error),
            }
        };
        match result {
            Ok(status) => {
                self.bit_val = bits.value & low_mask(bits.count);
                self.bit_cnt = bits.count;
                Ok(Progress {
                    consumed: bits.position,
                    written,
                    status,
                })
            }
            Err(error) => {
                self.phase = Phase::Failed(error);
                Err(error)
            }
        }
    }

    fn step(
        &mut self,
        bits: &mut Bits<'_>,
        output: &mut [u8],
        written: &mut usize,
    ) -> Result<Flow, DecodeError> {
        if self.window.is_full() {
            if self.remaining < 0 {
                return Err(DecodeError::MetaBlockLengthExceeded);
            }
            *written += self.window.flush(&mut output[*written..]);
            if self.window.position != self.window.flushed {
                return Ok(Flow::NeedsOutput);
            }
            self.window.position = 0;
            self.window.flushed = 0;
            self.window.wrapped = true;
        }
        match self.phase {
            Phase::StreamHeader => self.stream_header(bits),
            Phase::MetaBlockHeader => self.meta_block_header(bits),
            Phase::Metadata => {
                self.remaining -= bits.copy_or_skip(None, self.remaining as usize) as i32;
                if self.remaining != 0 {
                    return Ok(Flow::NeedsInput);
                }
                self.phase = Phase::MetaBlockEnd;
                Ok(Flow::Continue)
            }
            Phase::Uncompressed => {
                while self.remaining != 0 {
                    if !self.window.reserve() {
                        return Ok(Flow::Continue);
                    }
                    let count = (self.remaining as usize)
                        .min(self.window.buffer.len() - self.window.position);
                    let pos = self.window.position;
                    let taken =
                        bits.copy_or_skip(Some(&mut self.window.buffer[pos..pos + count]), count);
                    self.window.position += taken;
                    self.remaining -= taken as i32;
                    if taken < count {
                        return Ok(Flow::NeedsInput);
                    }
                }
                self.phase = Phase::MetaBlockEnd;
                Ok(Flow::Continue)
            }
            Phase::Commands(step) => self.commands(bits, step),
            Phase::MetaBlockEnd => {
                if !self.is_last {
                    self.remaining = 0;
                    self.phase = Phase::MetaBlockHeader;
                } else {
                    if bits.align() != 0 {
                        return Err(DecodeError::PaddingBitsNotZero);
                    }
                    bits.unload();
                    self.phase = Phase::Flush;
                }
                Ok(Flow::Continue)
            }
            Phase::Flush => {
                if self.remaining < 0 {
                    return Err(DecodeError::MetaBlockLengthExceeded);
                }
                *written += self.window.flush(&mut output[*written..]);
                if self.window.position != self.window.flushed {
                    return Ok(Flow::NeedsOutput);
                }
                self.phase = Phase::Done;
                Ok(Flow::Done)
            }
            Phase::Done => Ok(Flow::Done),
            Phase::Failed(error) => Err(error),
        }
    }

    fn stream_header(&mut self, bits: &mut Bits<'_>) -> Result<Flow, DecodeError> {
        bits.refill();
        let (avail, w) = (bits.count, bits.value as u32);
        let (wb, used) = if avail < 1 {
            return Ok(Flow::NeedsInput);
        } else if w & 1 == 0 {
            (16, 1)
        } else if avail < 4 {
            return Ok(Flow::NeedsInput);
        } else if (w >> 1) & 7 != 0 {
            (17 + ((w >> 1) & 7), 4)
        } else if avail < 7 {
            return Ok(Flow::NeedsInput);
        } else {
            match (w >> 4) & 7 {
                1 => return Err(DecodeError::InvalidWindowBits),
                0 => (17, 7),
                n => (8 + n, 7),
            }
        };
        bits.consume(used);
        self.window_size = 1 << wb;
        self.phase = Phase::MetaBlockHeader;
        Ok(Flow::Continue)
    }

    fn meta_block_header(&mut self, bits: &mut Bits<'_>) -> Result<Flow, DecodeError> {
        if self.hdr_buf.is_empty() {
            bits.unload();
            let saved = (bits.value, bits.count, bits.position);
            if self.parse_meta_header(bits)?.is_some() {
                return Ok(Flow::Continue);
            }
            bits.value = saved.0;
            bits.count = saved.1;
            self.hdr_buf.extend_from_slice(&bits.input[saved.2..]);
            bits.position = bits.input.len();
            return Ok(Flow::NeedsInput);
        }
        let mut buf = core::mem::take(&mut self.hdr_buf);
        loop {
            let add = (bits.input.len() - bits.position).min(65536);
            buf.extend_from_slice(&bits.input[bits.position..bits.position + add]);
            bits.position += add;
            let mut hbits = Bits {
                value: bits.value,
                count: bits.count,
                input: &buf,
                position: 0,
            };
            match self.parse_meta_header(&mut hbits) {
                Ok(Some(())) => {
                    hbits.unload();
                    let unused = buf.len() - hbits.position;
                    bits.position -= unused;
                    bits.value = hbits.value;
                    bits.count = hbits.count;
                    return Ok(Flow::Continue);
                }
                Ok(None) if bits.position < bits.input.len() => continue,
                Ok(None) => {
                    self.hdr_buf = buf;
                    return Ok(Flow::NeedsInput);
                }
                Err(error) => return Err(error),
            }
        }
    }
}
