use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use crate::checksum::{adler32, crc32};

mod table;

use table::{
    CODE_LENGTH_CODES, CODE_LENGTH_ROOT_BITS, CODE_LENGTH_TABLE_ENTRIES, CODE_LENGTHS_CAPACITY,
    Code, CodeKind, DISTANCE_ROOT_BITS, DISTANCE_TABLE_ENTRIES, END_OF_BLOCK,
    FIXED_DISTANCE_ROOT_BITS, FIXED_DISTANCES, FIXED_LENGTH_ROOT_BITS, FIXED_LENGTHS,
    LENGTH_ROOT_BITS, LENGTH_TABLE_ENTRIES, OP_END_OF_BLOCK, OP_EXTRA_BITS_MASK, OP_INVALID,
    OP_LITERAL, WORK_ENTRIES, build,
};

const WINDOW_BYTES: usize = 1 << 15;
const CODE_LENGTH_ORDER: [u8; CODE_LENGTH_CODES] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InflateFlush {
    NoFlush,
    SyncFlush,
    Finish,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InflateStatus {
    Ok,
    StreamEnd,
    BufError,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InflateError {
    NeedDict { dictionary_id: u32 },
    Stream,
    Data,
    Memory,
}

impl InflateError {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NeedDict { .. } => "need dictionary",
            Self::Stream => "stream error",
            Self::Data => "data error",
            Self::Memory => "insufficient memory",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Raw,
    Zlib,
    Gzip,
    Auto,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Wrapper {
    Unknown,
    Zlib,
    Gzip { flags: u16 },
}

#[derive(Clone, Copy)]
struct TableSizes {
    lengths: usize,
    distances: usize,
    code_lengths: usize,
}

#[derive(Clone, Copy)]
enum Mode {
    Header,
    GzipFlags,
    GzipTime,
    GzipOs,
    GzipExtraLength,
    GzipExtra {
        remaining: usize,
    },
    GzipName,
    GzipComment,
    GzipHeaderCrc,
    DictionaryId,
    Dictionary,
    BlockHeader,
    StoredLengths,
    StoredCopy {
        remaining: usize,
    },
    TableSizes,
    CodeLengthCodes {
        sizes: TableSizes,
        have: usize,
    },
    CodeLengths {
        sizes: TableSizes,
        have: usize,
    },
    Length,
    Literal {
        byte: u8,
    },
    LengthExtra {
        length: usize,
        extra: u32,
    },
    Distance {
        length: usize,
    },
    DistanceExtra {
        length: usize,
        distance: usize,
        extra: u32,
    },
    Match {
        length: usize,
        distance: usize,
    },
    Check,
    TotalLength,
    Done,
    Bad,
}

#[derive(Clone, Copy)]
enum Source {
    Fixed,
    CodeLengths,
    Dynamic,
}

enum Stop {
    Suspend,
    StreamEnd,
    NeedDictionary,
    Data,
}

type Step = Result<(), Stop>;

struct Input<'a> {
    bytes: &'a [u8],
    pos: usize,
    hold: u64,
    bits: u32,
}

impl<'a> Input<'a> {
    #[inline(always)]
    fn pull_byte(&mut self) -> Result<(), Stop> {
        let Some(&byte) = self.bytes.get(self.pos) else {
            return Err(Stop::Suspend);
        };
        self.pos += 1;
        self.hold |= u64::from(byte) << self.bits;
        self.bits += 8;
        Ok(())
    }

    #[inline(always)]
    fn need(&mut self, count: u32) -> Result<(), Stop> {
        while self.bits < count {
            self.pull_byte()?;
        }
        Ok(())
    }

    #[inline(always)]
    fn peek(&self, count: u32) -> usize {
        (self.hold & ((1u64 << count) - 1)) as usize
    }

    #[inline(always)]
    fn consume(&mut self, count: u32) {
        self.hold >>= count;
        self.bits -= count;
    }

    #[inline(always)]
    fn take(&mut self, count: u32) -> Result<usize, Stop> {
        self.need(count)?;
        let val = self.peek(count);
        self.consume(count);
        Ok(val)
    }

    #[inline(always)]
    fn clear(&mut self) {
        self.hold = 0;
        self.bits = 0;
    }

    #[inline(always)]
    fn align_byte(&mut self) {
        self.consume(self.bits & 7);
    }
}

struct Output<'a> {
    bytes: &'a mut [u8],
    filled: usize,
    counted_from: usize,
}

impl<'a> Output<'a> {
    #[inline(always)]
    fn remaining(&self) -> usize {
        self.bytes.len() - self.filled
    }

    #[inline(always)]
    fn extend(&mut self, data: &[u8]) {
        self.bytes[self.filled..self.filled + data.len()].copy_from_slice(data);
        self.filled += data.len();
    }

    #[inline(always)]
    fn copy_match(&mut self, distance: usize, count: usize) {
        let start = self.filled - distance;
        if count <= distance {
            self.bytes.copy_within(start..start + count, self.filled);
        } else {
            let mut copied = 0;
            while copied < count {
                let chunk = (self.filled + copied - start).min(count - copied);
                self.bytes
                    .copy_within(start..start + chunk, self.filled + copied);
                copied += chunk;
            }
        }
        self.filled += count;
    }
}

#[derive(Clone)]
struct Window {
    bytes: Box<[u8]>,
    have: usize,
    next: usize,
}

impl Window {
    fn new() -> Self {
        Self {
            bytes: vec![0; WINDOW_BYTES].into_boxed_slice(),
            have: 0,
            next: 0,
        }
    }

    fn extend(&mut self, data: &[u8]) {
        if data.len() >= WINDOW_BYTES {
            self.bytes
                .copy_from_slice(&data[data.len() - WINDOW_BYTES..]);
            self.next = 0;
            self.have = WINDOW_BYTES;
            return;
        }
        let (end_part, start_part) = data.split_at((WINDOW_BYTES - self.next).min(data.len()));
        self.bytes[self.next..self.next + end_part.len()].copy_from_slice(end_part);
        if start_part.is_empty() {
            self.next = (self.next + end_part.len()) % WINDOW_BYTES;
            self.have = (self.have + end_part.len()).min(WINDOW_BYTES);
        } else {
            self.bytes[..start_part.len()].copy_from_slice(start_part);
            self.next = start_part.len();
            self.have = WINDOW_BYTES;
        }
    }

    fn source(&self, back: usize, count: usize) -> (&[u8], &[u8]) {
        let start = if back <= self.next {
            self.next - back
        } else {
            WINDOW_BYTES - (back - self.next)
        };
        let first = count.min(WINDOW_BYTES - start);
        (
            &self.bytes[start..start + first],
            &self.bytes[..count - first],
        )
    }
}

#[derive(Clone)]
struct Tables {
    code_lengths: [Code; CODE_LENGTH_TABLE_ENTRIES],
    lengths: [Code; LENGTH_TABLE_ENTRIES],
    distances: [Code; DISTANCE_TABLE_ENTRIES],
    lens: [u16; CODE_LENGTHS_CAPACITY],
    work: [u16; WORK_ENTRIES],
}

impl Tables {
    const EMPTY: Self = Self {
        code_lengths: [Code::EMPTY; CODE_LENGTH_TABLE_ENTRIES],
        lengths: [Code::EMPTY; LENGTH_TABLE_ENTRIES],
        distances: [Code::EMPTY; DISTANCE_TABLE_ENTRIES],
        lens: [0; CODE_LENGTHS_CAPACITY],
        work: [0; WORK_ENTRIES],
    };
}

#[derive(Clone)]
pub struct Inflate {
    mode: Mode,
    format: Format,
    window_bits: Option<u32>,
    wrapper: Wrapper,
    last_block: bool,
    have_dictionary: bool,
    hold: u64,
    bits: u32,
    checksum: u32,
    crc: u32,
    total: u64,
    total_in: u64,
    message: Option<&'static str>,
    length_source: Source,
    length_bits: u32,
    distance_source: Source,
    distance_bits: u32,
    tables: Box<Tables>,
    window: Window,
}

impl Inflate {
    pub fn new(window_bits: i32) -> Result<Self, InflateError> {
        let (format, bits) = if window_bits < 0 {
            if window_bits < -15 {
                return Err(InflateError::Stream);
            }
            (Format::Raw, -window_bits)
        } else {
            let format = match window_bits {
                0..16 => Format::Zlib,
                16..32 => Format::Gzip,
                32..48 => Format::Auto,
                _ => return Err(InflateError::Stream),
            };
            (format, window_bits & 15)
        };
        if bits != 0 && !(8..=15).contains(&bits) {
            return Err(InflateError::Stream);
        }
        Ok(Self {
            mode: Mode::Header,
            format,
            window_bits: (bits != 0).then_some(bits as u32),
            wrapper: Wrapper::Unknown,
            last_block: false,
            have_dictionary: false,
            hold: 0,
            bits: 0,
            checksum: 1,
            crc: 0,
            total: 0,
            total_in: 0,
            message: None,
            length_source: Source::Fixed,
            length_bits: 0,
            distance_source: Source::Fixed,
            distance_bits: 0,
            tables: Box::new(Tables::EMPTY),
            window: Window::new(),
        })
    }

    pub fn reset(&mut self) {
        self.mode = Mode::Header;
        self.wrapper = Wrapper::Unknown;
        self.last_block = false;
        self.have_dictionary = false;
        self.hold = 0;
        self.bits = 0;
        self.checksum = 1;
        self.crc = 0;
        self.total = 0;
        self.total_in = 0;
        self.message = None;
        self.length_source = Source::Fixed;
        self.length_bits = 0;
        self.distance_source = Source::Fixed;
        self.distance_bits = 0;
        *self.tables = Tables::EMPTY;
        self.window.have = 0;
        self.window.next = 0;
    }

    pub fn inflate(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: InflateFlush,
    ) -> Result<InflateStatus, InflateError> {
        let mut inp = Input {
            bytes: input,
            pos: 0,
            hold: self.hold,
            bits: self.bits,
        };
        let mut out = Output {
            bytes: output,
            filled: 0,
            counted_from: 0,
        };
        let stop = self.run(&mut inp, &mut out);
        let read = inp.pos;
        (self.hold, self.bits) = (inp.hold, inp.bits);
        let counted = &out.bytes[out.counted_from..out.filled];
        let written = counted.len();
        self.total_in += read as u64;
        self.total = self.total.wrapping_add(written as u64);
        let dictionary_id = self.checksum;
        if !counted.is_empty() {
            if self.format != Format::Raw {
                match self.wrapper {
                    Wrapper::Zlib => self.checksum = adler32(self.checksum, counted),
                    Wrapper::Unknown | Wrapper::Gzip { .. } => {
                        self.crc = crc32(self.crc, counted);
                    }
                }
            }
            self.window.extend(counted);
        }
        match stop {
            Stop::Suspend if (read == 0 && written == 0) || flush == InflateFlush::Finish => {
                Ok(InflateStatus::BufError)
            }
            Stop::Suspend => Ok(InflateStatus::Ok),
            Stop::StreamEnd => Ok(InflateStatus::StreamEnd),
            Stop::NeedDictionary => Err(InflateError::NeedDict { dictionary_id }),
            Stop::Data => Err(InflateError::Data),
        }
    }

    pub fn set_dictionary(&mut self, dictionary: &[u8]) -> Result<(), InflateError> {
        let waiting = matches!(self.mode, Mode::Dictionary);
        if self.format != Format::Raw && !waiting {
            return Err(InflateError::Stream);
        }
        if waiting && adler32(1, dictionary) != self.checksum {
            return Err(InflateError::Data);
        }
        self.window.extend(dictionary);
        self.have_dictionary = true;
        Ok(())
    }

    pub const fn total_in(&self) -> u64 {
        self.total_in
    }

    pub const fn total_out(&self) -> u64 {
        self.total
    }

    pub const fn message(&self) -> Option<&'static str> {
        self.message
    }

    const fn fail(&mut self, message: &'static str) -> Stop {
        self.mode = Mode::Bad;
        self.message = Some(message);
        Stop::Data
    }

    fn gzip_flag(&self, flag: u16) -> bool {
        matches!(self.wrapper, Wrapper::Gzip { flags } if flags & flag != 0)
    }

    fn header_crc(&mut self, bytes: &[u8]) {
        if self.gzip_flag(0x0200) {
            self.checksum = crc32(self.checksum, bytes);
        }
    }

    fn gzip_string(&mut self, input: &mut Input<'_>) -> Step {
        let rest = &input.bytes[input.pos..];
        if rest.is_empty() {
            return Err(Stop::Suspend);
        }
        let (bytes, done) = match rest.iter().position(|&b| b == 0) {
            Some(end) => (&rest[..=end], true),
            None => (rest, false),
        };
        self.header_crc(bytes);
        input.pos += bytes.len();
        if done { Ok(()) } else { Err(Stop::Suspend) }
    }

    fn length_codes(&self) -> &[Code] {
        match self.length_source {
            Source::Fixed => &*FIXED_LENGTHS,
            Source::CodeLengths => &self.tables.code_lengths,
            Source::Dynamic => &self.tables.lengths,
        }
    }

    fn distance_codes(&self) -> &[Code] {
        match self.distance_source {
            Source::Fixed => &*FIXED_DISTANCES,
            Source::Dynamic | Source::CodeLengths => &self.tables.distances,
        }
    }

    fn run(&mut self, input: &mut Input<'_>, output: &mut Output<'_>) -> Stop {
        loop {
            let step = match self.mode {
                Mode::Header => self.step_header(input),
                Mode::GzipFlags => self.step_gzip_flags(input),
                Mode::GzipTime => self.step_gzip_bytes(input, 4, Mode::GzipOs),
                Mode::GzipOs => self.step_gzip_bytes(input, 2, Mode::GzipExtraLength),
                Mode::GzipExtraLength => self.step_gzip_extra_len(input),
                Mode::GzipExtra { remaining } => self.step_gzip_extra(input, remaining),
                Mode::GzipName => self.step_gzip_str(input, 0x0800, Mode::GzipComment),
                Mode::GzipComment => self.step_gzip_str(input, 0x1000, Mode::GzipHeaderCrc),
                Mode::GzipHeaderCrc => self.step_gzip_hcrc(input),
                Mode::DictionaryId => input.need(32).map(|()| {
                    self.checksum = (input.hold as u32).swap_bytes();
                    input.clear();
                    self.mode = Mode::Dictionary;
                }),
                Mode::Dictionary => {
                    if !self.have_dictionary {
                        Err(Stop::NeedDictionary)
                    } else {
                        self.checksum = 1;
                        self.mode = Mode::BlockHeader;
                        Ok(())
                    }
                }
                Mode::BlockHeader => self.step_block_header(input),
                Mode::StoredLengths => self.step_stored_lengths(input),
                Mode::StoredCopy { remaining } => self.step_stored_copy(input, output, remaining),
                Mode::TableSizes => self.step_table_sizes(input),
                Mode::CodeLengthCodes { sizes, have } => {
                    self.step_code_length_codes(input, sizes, have)
                }
                Mode::CodeLengths { sizes, have } => self.step_code_lengths(input, sizes, have),
                Mode::Length => self.step_length(input, output),
                Mode::Literal { byte } => {
                    if output.remaining() == 0 {
                        Err(Stop::Suspend)
                    } else {
                        output.bytes[output.filled] = byte;
                        output.filled += 1;
                        self.mode = Mode::Length;
                        Ok(())
                    }
                }
                Mode::LengthExtra { length, extra } => {
                    let add = if extra != 0 { input.take(extra) } else { Ok(0) };
                    add.map(|a| self.mode = Mode::Distance { length: length + a })
                }
                Mode::Distance { length } => self.step_distance(input, length),
                Mode::DistanceExtra {
                    length,
                    distance,
                    extra,
                } => {
                    let add = if extra != 0 { input.take(extra) } else { Ok(0) };
                    add.map(|a| {
                        self.mode = Mode::Match {
                            length,
                            distance: distance + a,
                        };
                    })
                }
                Mode::Match { length, distance } => self.step_copy(output, length, distance),
                Mode::Check => self.step_check(input, output),
                Mode::TotalLength => self.step_total_length(input),
                Mode::Done => Err(Stop::StreamEnd),
                Mode::Bad => {
                    self.message = Some("repeated call with bad state");
                    Err(Stop::Data)
                }
            };
            if let Err(stop) = step {
                return stop;
            }
        }
    }

    fn step_header(&mut self, input: &mut Input<'_>) -> Step {
        if self.format == Format::Raw {
            self.mode = Mode::BlockHeader;
            return Ok(());
        }
        input.need(16)?;
        if matches!(self.format, Format::Gzip | Format::Auto) && input.hold == 0x8B1F {
            self.checksum = crc32(0, &input.hold.to_le_bytes()[..2]);
            input.clear();
            self.mode = Mode::GzipFlags;
            return Ok(());
        }
        let first = input.peek(8);
        let second = (input.hold >> 8) as usize;
        if !matches!(self.format, Format::Zlib | Format::Auto)
            || !((first << 8) + second).is_multiple_of(31)
        {
            return Err(self.fail("incorrect header check"));
        }
        if input.peek(4) != 8 {
            return Err(self.fail("unknown compression method"));
        }
        input.consume(4);
        let window = input.peek(4) as u32 + 8;
        if window > 15 || window > self.window_bits.unwrap_or(window) {
            return Err(self.fail("invalid window size"));
        }
        self.wrapper = Wrapper::Zlib;
        self.checksum = 1;
        let preset = input.hold & 0x200 != 0;
        input.clear();
        self.mode = if preset {
            Mode::DictionaryId
        } else {
            Mode::BlockHeader
        };
        Ok(())
    }

    fn step_gzip_flags(&mut self, input: &mut Input<'_>) -> Step {
        input.need(16)?;
        let b = input.hold.to_le_bytes();
        let flags = u16::from_le_bytes([b[0], b[1]]);
        self.wrapper = Wrapper::Gzip { flags };
        if (flags & 0xFF) != 8 {
            return Err(self.fail("unknown compression method"));
        }
        if flags & 0xE000 != 0 {
            return Err(self.fail("unknown header flags set"));
        }
        self.header_crc(&b[..2]);
        input.clear();
        self.mode = Mode::GzipTime;
        Ok(())
    }

    fn step_gzip_bytes(&mut self, input: &mut Input<'_>, count: usize, next: Mode) -> Step {
        input.need((count * 8) as u32)?;
        self.header_crc(&input.hold.to_le_bytes()[..count]);
        input.clear();
        self.mode = next;
        Ok(())
    }

    fn step_gzip_extra_len(&mut self, input: &mut Input<'_>) -> Step {
        if !self.gzip_flag(0x0400) {
            self.mode = Mode::GzipName;
            return Ok(());
        }
        input.need(16)?;
        let remaining = input.peek(16);
        self.header_crc(&input.hold.to_le_bytes()[..2]);
        input.clear();
        self.mode = Mode::GzipExtra { remaining };
        Ok(())
    }

    fn step_gzip_extra(&mut self, input: &mut Input<'_>, remaining: usize) -> Step {
        let avail = remaining.min(input.bytes.len() - input.pos);
        if avail > 0 {
            self.header_crc(&input.bytes[input.pos..input.pos + avail]);
            input.pos += avail;
        }
        let rem = remaining - avail;
        if rem != 0 {
            self.mode = Mode::GzipExtra { remaining: rem };
            return Err(Stop::Suspend);
        }
        self.mode = Mode::GzipName;
        Ok(())
    }

    fn step_gzip_str(&mut self, input: &mut Input<'_>, flag: u16, next: Mode) -> Step {
        if self.gzip_flag(flag) {
            self.gzip_string(input)?;
        }
        self.mode = next;
        Ok(())
    }

    fn step_gzip_hcrc(&mut self, input: &mut Input<'_>) -> Step {
        if self.gzip_flag(0x0200) {
            input.need(16)?;
            if (input.hold as u32) != (self.checksum & 0xFFFF) {
                return Err(self.fail("header crc mismatch"));
            }
            input.clear();
        }
        self.crc = 0;
        self.checksum = 0;
        self.mode = Mode::BlockHeader;
        Ok(())
    }

    fn step_block_header(&mut self, input: &mut Input<'_>) -> Step {
        if self.last_block {
            input.align_byte();
            self.mode = Mode::Check;
            return Ok(());
        }
        let hdr = input.take(3)?;
        self.last_block = (hdr & 1) != 0;
        self.mode = match hdr >> 1 {
            0 => Mode::StoredLengths,
            1 => {
                self.length_source = Source::Fixed;
                self.length_bits = FIXED_LENGTH_ROOT_BITS as u32;
                self.distance_source = Source::Fixed;
                self.distance_bits = FIXED_DISTANCE_ROOT_BITS as u32;
                Mode::Length
            }
            2 => Mode::TableSizes,
            _ => return Err(self.fail("invalid block type")),
        };
        Ok(())
    }

    fn step_stored_lengths(&mut self, input: &mut Input<'_>) -> Step {
        input.align_byte();
        input.need(32)?;
        let word = input.hold as u32;
        let len = word & 0xFFFF;
        if len != (word >> 16) ^ 0xFFFF {
            return Err(self.fail("invalid stored block lengths"));
        }
        input.clear();
        self.mode = Mode::StoredCopy {
            remaining: len as usize,
        };
        Ok(())
    }

    fn step_stored_copy(
        &mut self,
        input: &mut Input<'_>,
        output: &mut Output<'_>,
        mut remaining: usize,
    ) -> Step {
        while remaining != 0 {
            let count = remaining
                .min(output.remaining())
                .min(input.bytes.len() - input.pos);
            if count == 0 {
                self.mode = Mode::StoredCopy { remaining };
                return Err(Stop::Suspend);
            }
            output.extend(&input.bytes[input.pos..input.pos + count]);
            input.pos += count;
            remaining -= count;
        }
        self.mode = Mode::BlockHeader;
        Ok(())
    }

    fn step_table_sizes(&mut self, input: &mut Input<'_>) -> Step {
        input.need(14)?;
        let lengths = input.peek(5) + 257;
        input.consume(5);
        let distances = input.peek(5) + 1;
        input.consume(5);
        let code_lengths = input.peek(4) + 4;
        input.consume(4);
        if lengths > 286 || distances > 30 {
            return Err(self.fail("too many length or distance symbols"));
        }
        self.mode = Mode::CodeLengthCodes {
            sizes: TableSizes {
                lengths,
                distances,
                code_lengths,
            },
            have: 0,
        };
        Ok(())
    }

    fn step_code_length_codes(
        &mut self,
        input: &mut Input<'_>,
        sizes: TableSizes,
        mut have: usize,
    ) -> Step {
        while have < sizes.code_lengths {
            let Ok(v) = input.take(3) else {
                self.mode = Mode::CodeLengthCodes { sizes, have };
                return Err(Stop::Suspend);
            };
            self.tables.lens[usize::from(CODE_LENGTH_ORDER[have])] = v as u16;
            have += 1;
        }
        while have < CODE_LENGTH_CODES {
            self.tables.lens[usize::from(CODE_LENGTH_ORDER[have])] = 0;
            have += 1;
        }
        let t = &mut *self.tables;
        let Some(root) = build(
            CodeKind::CodeLengths,
            &t.lens[..CODE_LENGTH_CODES],
            &mut t.code_lengths,
            CODE_LENGTH_ROOT_BITS,
            &mut t.work,
        ) else {
            return Err(self.fail("invalid code lengths set"));
        };
        self.length_source = Source::CodeLengths;
        self.length_bits = root as u32;
        self.mode = Mode::CodeLengths { sizes, have: 0 };
        Ok(())
    }

    fn step_code_lengths(
        &mut self,
        input: &mut Input<'_>,
        sizes: TableSizes,
        mut have: usize,
    ) -> Step {
        let total = sizes.lengths + sizes.distances;
        while have < total {
            let here = match lookup(input, self.length_codes(), self.length_bits) {
                Ok(h) => h,
                Err(Stop::Suspend) => {
                    self.mode = Mode::CodeLengths { sizes, have };
                    return Err(Stop::Suspend);
                }
                Err(stop) => return Err(stop),
            };
            let bits = u32::from(here.bits);
            let (extra, min_count, val) = match here.value {
                0..=15 => {
                    input.consume(bits);
                    self.tables.lens[have] = here.value;
                    have += 1;
                    continue;
                }
                16 => (2, 3, None),
                17 => (3, 3, Some(0)),
                _ => (7, 11, Some(0)),
            };
            if let Err(stop) = input.need(bits + extra) {
                self.mode = Mode::CodeLengths { sizes, have };
                return Err(stop);
            }
            input.consume(bits);
            let fill_val = match val {
                Some(v) => v,
                None if have == 0 => return Err(self.fail("invalid bit length repeat")),
                None => self.tables.lens[have - 1],
            };
            let count = min_count + input.peek(extra);
            input.consume(extra);
            if have + count > total {
                return Err(self.fail("invalid bit length repeat"));
            }
            self.tables.lens[have..have + count].fill(fill_val);
            have += count;
        }
        if self.tables.lens[END_OF_BLOCK] == 0 {
            return Err(self.fail("invalid code -- missing end-of-block"));
        }
        let t = &mut *self.tables;
        let Some(lroot) = build(
            CodeKind::Lengths,
            &t.lens[..sizes.lengths],
            &mut t.lengths,
            LENGTH_ROOT_BITS,
            &mut t.work,
        ) else {
            return Err(self.fail("invalid literal/lengths set"));
        };
        let Some(droot) = build(
            CodeKind::Distances,
            &t.lens[sizes.lengths..total],
            &mut t.distances,
            DISTANCE_ROOT_BITS,
            &mut t.work,
        ) else {
            return Err(self.fail("invalid distances set"));
        };
        self.length_source = Source::Dynamic;
        self.length_bits = lroot as u32;
        self.distance_source = Source::Dynamic;
        self.distance_bits = droot as u32;
        self.mode = Mode::Length;
        Ok(())
    }

    fn step_length(&mut self, input: &mut Input<'_>, output: &mut Output<'_>) -> Step {
        loop {
            let here = decode(input, self.length_codes(), self.length_bits)?;
            if here.op == OP_LITERAL {
                if output.remaining() == 0 {
                    self.mode = Mode::Literal {
                        byte: here.value as u8,
                    };
                    return Err(Stop::Suspend);
                }
                output.bytes[output.filled] = here.value as u8;
                output.filled += 1;
                continue;
            }
            if here.op & OP_END_OF_BLOCK != 0 {
                self.mode = Mode::BlockHeader;
                return Ok(());
            }
            if here.op & OP_INVALID != 0 {
                return Err(self.fail("invalid literal/length code"));
            }
            let extra = u32::from(here.op & OP_EXTRA_BITS_MASK);
            let mut length = usize::from(here.value);
            if extra != 0 {
                if input.need(extra).is_err() {
                    self.mode = Mode::LengthExtra { length, extra };
                    return Err(Stop::Suspend);
                }
                length += input.peek(extra);
                input.consume(extra);
            }
            self.mode = Mode::Distance { length };
            return Ok(());
        }
    }

    fn step_distance(&mut self, input: &mut Input<'_>, length: usize) -> Step {
        let here = decode(input, self.distance_codes(), self.distance_bits)?;
        if here.op & OP_INVALID != 0 {
            return Err(self.fail("invalid distance code"));
        }
        let extra = u32::from(here.op & OP_EXTRA_BITS_MASK);
        let mut distance = usize::from(here.value);
        if extra != 0 {
            if input.need(extra).is_err() {
                self.mode = Mode::DistanceExtra {
                    length,
                    distance,
                    extra,
                };
                return Err(Stop::Suspend);
            }
            distance += input.peek(extra);
            input.consume(extra);
        }
        self.mode = Mode::Match { length, distance };
        Ok(())
    }

    fn step_copy(&mut self, output: &mut Output<'_>, mut length: usize, distance: usize) -> Step {
        loop {
            let left = output.remaining();
            if left == 0 {
                self.mode = Mode::Match { length, distance };
                return Err(Stop::Suspend);
            }
            let written = output.filled;
            let count = if distance > written {
                let back = distance - written;
                if back > self.window.have {
                    return Err(self.fail("invalid distance too far back"));
                }
                let count = back.min(length).min(left);
                let (end_part, start_part) = self.window.source(back, count);
                output.extend(end_part);
                output.extend(start_part);
                count
            } else {
                let count = length.min(left);
                output.copy_match(distance, count);
                count
            };
            length -= count;
            if length == 0 {
                self.mode = Mode::Length;
                return Ok(());
            }
        }
    }

    fn step_check(&mut self, input: &mut Input<'_>, output: &mut Output<'_>) -> Step {
        if self.format != Format::Raw {
            input.need(32)?;
            self.total = self.total.wrapping_add(output.filled as u64);
            let filled = &output.bytes[..output.filled];
            let given = match self.wrapper {
                Wrapper::Zlib => {
                    self.checksum = adler32(self.checksum, filled);
                    (input.hold as u32).swap_bytes()
                }
                Wrapper::Unknown | Wrapper::Gzip { .. } => {
                    self.crc = crc32(self.crc, filled);
                    self.checksum = self.crc;
                    input.hold as u32
                }
            };
            output.counted_from = output.filled;
            if given != self.checksum {
                return Err(self.fail("incorrect data check"));
            }
            input.clear();
        }
        self.mode = Mode::TotalLength;
        Ok(())
    }

    fn step_total_length(&mut self, input: &mut Input<'_>) -> Step {
        if self.format != Format::Raw && self.wrapper != Wrapper::Zlib {
            input.need(32)?;
            if (input.hold as u32) != (self.total as u32) {
                return Err(self.fail("incorrect length check"));
            }
            input.clear();
        }
        self.mode = Mode::Done;
        Err(Stop::StreamEnd)
    }
}

#[inline(always)]
fn lookup(input: &mut Input<'_>, table: &[Code], root_bits: u32) -> Result<Code, Stop> {
    loop {
        let here = table[input.peek(root_bits)];
        if u32::from(here.bits) <= input.bits {
            return Ok(here);
        }
        input.pull_byte()?;
    }
}

#[inline(always)]
fn decode(input: &mut Input<'_>, table: &[Code], root_bits: u32) -> Result<Code, Stop> {
    let mut here = lookup(input, table, root_bits)?;
    if here.is_subtable() {
        let last = here;
        let last_bits = u32::from(last.bits);
        here = loop {
            let idx = input.peek(last_bits + u32::from(last.op)) >> last_bits;
            let entry = table[usize::from(last.value) + idx];
            if last_bits + u32::from(entry.bits) <= input.bits {
                break entry;
            }
            input.pull_byte()?;
        };
        input.consume(last_bits);
    }
    input.consume(u32::from(here.bits));
    Ok(here)
}

pub fn inflate_all(
    window_bits: i32,
    input: &[u8],
    output_bytes: usize,
) -> Result<(InflateStatus, Vec<u8>), InflateError> {
    let mut inflate = Inflate::new(window_bits)?;
    let mut output = vec![0; output_bytes];
    let status = inflate.inflate(input, &mut output, InflateFlush::NoFlush)?;
    output.truncate(inflate.total_out() as usize);
    Ok((status, output))
}
