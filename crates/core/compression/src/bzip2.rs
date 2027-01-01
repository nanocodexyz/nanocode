mod decode;
mod encode;

use alloc::vec::Vec;
use core::fmt;

use decode::{Decoder, Phase};
use encode::{BitWriter, BwtScratch, EncoderTables};

const BLOCK_BYTES_PER_LEVEL: usize = 100_000;
const BYTE_VALUES: usize = 256;
const ALPHABET_SIZE_MAX: usize = BYTE_VALUES + 2;
const CODE_LENGTH_SLOTS: usize = 23;
const GROUPS_MAX: usize = 6;
const GROUP_SYMBOLS: usize = 50;
const SELECTORS_MAX: usize = 2 + BLOCK_BYTES_PER_LEVEL * 9 / GROUP_SYMBOLS;
const RUN_A: u16 = 0;
const RUN_B: u16 = 1;
const STREAM_MAGIC: [u8; 3] = *b"BZh";
const BLOCK_MAGIC: u64 = 0x3141_5926_5359;
const END_MAGIC: u64 = 0x1772_4538_5090;

const CRC_INITIAL: u32 = u32::MAX;
const CRC_TABLE: [u32; BYTE_VALUES] = {
    let mut table = [0u32; BYTE_VALUES];
    let mut i = 0;
    while i < BYTE_VALUES {
        let mut v = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            v = if v & 0x8000_0000 != 0 {
                (v << 1) ^ 0x04C1_1DB7
            } else {
                v << 1
            };
            bit += 1;
        }
        table[i] = v;
        i += 1;
    }
    table
};

fn crc_update(crc: u32, byte: u8) -> u32 {
    (crc << 8) ^ CRC_TABLE[((crc >> 24) ^ u32::from(byte)) as usize]
}

const fn crc_combine(combined: u32, block: u32) -> u32 {
    combined.rotate_left(1) ^ block
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bzip2Error {
    Sequence,
    Data,
    DataMagic,
    Param,
}

impl fmt::Display for Bzip2Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Sequence => "bzip2: sequence of operations invalid",
            Self::Data => "bzip2: invalid data",
            Self::DataMagic => "bzip2: bz2 header missing",
            Self::Param => "bzip2: invalid parameters",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Level(u8);

impl Level {
    #[must_use]
    pub const fn new(level: u32) -> Option<Self> {
        if level >= 1 && level <= 9 {
            Some(Self(level as u8))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Run,
    Finish,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressStatus {
    Running,
    Finishing,
    StreamEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecompressStatus {
    InProgress,
    StreamEnd,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Running,
    Finishing(usize),
    Finished,
}

pub struct Compressor {
    level: Level,
    mode: Mode,
    draining: bool,
    block: Vec<u8>,
    block_limit: usize,
    run: Option<(u8, usize)>,
    in_use: [bool; BYTE_VALUES],
    block_crc: u32,
    combined_crc: u32,
    block_number: u32,
    writer: BitWriter,
    compressed: Vec<u8>,
    compressed_sent: usize,
    bwt: BwtScratch,
    tables: EncoderTables,
    total_in: u64,
    total_out: u64,
}

impl Compressor {
    #[must_use]
    pub fn new(level: Level) -> Self {
        Self {
            level,
            mode: Mode::Running,
            draining: false,
            block: Vec::new(),
            block_limit: BLOCK_BYTES_PER_LEVEL * level.0 as usize - 19,
            run: None,
            in_use: [false; BYTE_VALUES],
            block_crc: CRC_INITIAL,
            combined_crc: 0,
            block_number: 1,
            writer: BitWriter::default(),
            compressed: Vec::new(),
            compressed_sent: 0,
            bwt: BwtScratch::default(),
            tables: EncoderTables::default(),
            total_in: 0,
            total_out: 0,
        }
    }

    #[must_use]
    pub const fn total_in(&self) -> u64 {
        self.total_in
    }

    #[must_use]
    pub const fn total_out(&self) -> u64 {
        self.total_out
    }

    pub fn compress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: Action,
    ) -> Result<CompressStatus, Bzip2Error> {
        if input.is_empty() && action == Action::Run {
            return Ok(CompressStatus::Running);
        }
        match (self.mode, action) {
            (Mode::Finished, _) | (Mode::Finishing(_), Action::Run) => {
                return Err(Bzip2Error::Sequence);
            }
            (Mode::Finishing(rem), Action::Finish) if rem != input.len() => {
                return Err(Bzip2Error::Sequence);
            }
            (Mode::Running, Action::Finish) => self.mode = Mode::Finishing(input.len()),
            _ => {}
        }
        let (consumed, produced, progress) = self.advance(input, output);
        self.total_in += consumed as u64;
        self.total_out += produced as u64;
        if !progress {
            return Err(if action == Action::Run {
                Bzip2Error::Param
            } else {
                Bzip2Error::Sequence
            });
        }
        if action == Action::Run {
            return Ok(CompressStatus::Running);
        }
        if self.mode == Mode::Finishing(0)
            && self.run.is_none()
            && self.compressed_sent == self.compressed.len()
        {
            self.mode = Mode::Finished;
            Ok(CompressStatus::StreamEnd)
        } else {
            Ok(CompressStatus::Finishing)
        }
    }

    fn advance(&mut self, input: &[u8], output: &mut [u8]) -> (usize, usize, bool) {
        let (mut consumed, mut produced, mut progress) = (0, 0, false);
        loop {
            if self.draining {
                let pending = &self.compressed[self.compressed_sent..];
                let count = pending.len().min(output.len() - produced);
                output[produced..produced + count].copy_from_slice(&pending[..count]);
                produced += count;
                self.compressed_sent += count;
                progress |= count > 0;
                if self.compressed_sent < self.compressed.len()
                    || (self.mode == Mode::Finishing(0) && self.run.is_none())
                {
                    break;
                }
                self.block.clear();
                self.compressed.clear();
                self.compressed_sent = 0;
                self.block_crc = CRC_INITIAL;
                self.in_use.fill(false);
                self.block_number += 1;
                self.draining = false;
            }
            let avail = input.len() - consumed;
            let allowed = match self.mode {
                Mode::Running => avail,
                Mode::Finishing(rem) => avail.min(rem),
                Mode::Finished => 0,
            };
            let mut taken = 0;
            while taken < allowed && self.block.len() < self.block_limit {
                self.add_byte(input[consumed + taken]);
                taken += 1;
            }
            consumed += taken;
            if let Mode::Finishing(rem) = &mut self.mode {
                *rem -= taken;
            }
            progress |= taken > 0;
            if self.mode == Mode::Finishing(0) {
                if let Some((b, len)) = self.run.take() {
                    self.add_run(b, len);
                }
                self.compress_block(true);
                self.draining = true;
            } else if self.block.len() >= self.block_limit {
                self.compress_block(false);
                self.draining = true;
            } else if consumed == input.len() {
                break;
            }
        }
        (consumed, produced, progress)
    }

    fn add_byte(&mut self, byte: u8) {
        match self.run {
            None => self.run = Some((byte, 1)),
            Some((prev, 1)) if prev != byte => {
                self.run = Some((byte, 1));
                self.block_crc = crc_update(self.block_crc, prev);
                self.in_use[usize::from(prev)] = true;
                self.block.push(prev);
            }
            Some((prev, len)) if prev != byte || len == 255 => {
                self.run = Some((byte, 1));
                self.add_run(prev, len);
            }
            Some((_, ref mut len)) => *len += 1,
        }
    }

    fn add_run(&mut self, byte: u8, len: usize) {
        for _ in 0..len {
            self.block_crc = crc_update(self.block_crc, byte);
        }
        self.in_use[usize::from(byte)] = true;
        if len < 4 {
            self.block.extend(core::iter::repeat_n(byte, len));
        } else {
            let extra = len - 4;
            self.in_use[extra] = true;
            self.block.extend([byte; 4]);
            self.block.push(extra as u8);
        }
    }

    fn compress_block(&mut self, last: bool) {
        let out = &mut self.compressed;
        if self.block_number == 1 {
            self.writer = BitWriter::default();
            self.writer.write_bytes(out, &STREAM_MAGIC);
            self.writer.write(out, 8, u32::from(b'0' + self.level.0));
        }
        if !self.block.is_empty() {
            self.block_crc = !self.block_crc;
            self.combined_crc = crc_combine(self.combined_crc, self.block_crc);
            let origin = self.bwt.sort(&self.block);
            self.writer.write_u48(out, BLOCK_MAGIC);
            self.writer.write_bytes(out, &self.block_crc.to_be_bytes());
            self.writer.write(out, 1, 0);
            self.writer.write(out, 24, origin as u32);
            self.tables.encode(
                &self.block,
                &self.bwt.order[..self.block.len()],
                &self.in_use,
                &mut self.writer,
                out,
            );
        }
        if last {
            self.writer.write_u48(out, END_MAGIC);
            self.writer
                .write_bytes(out, &self.combined_crc.to_be_bytes());
            self.writer.finish(out);
        }
    }
}

pub struct Decompressor {
    decoder: Decoder,
    total_in: u64,
    total_out: u64,
}

impl Default for Decompressor {
    fn default() -> Self {
        Self::new()
    }
}

impl Decompressor {
    #[must_use]
    pub fn new() -> Self {
        Self {
            decoder: Decoder::new(),
            total_in: 0,
            total_out: 0,
        }
    }

    #[must_use]
    pub const fn total_in(&self) -> u64 {
        self.total_in
    }

    #[must_use]
    pub const fn total_out(&self) -> u64 {
        self.total_out
    }

    pub fn decompress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<DecompressStatus, Bzip2Error> {
        let (mut pos, mut written) = (0, 0);
        let result = self.decoder.run(input, &mut pos, output, &mut written);
        self.total_in += pos as u64;
        self.total_out += written as u64;
        if let Err(error) = result
            && !matches!(self.decoder.phase, Phase::Finished)
        {
            self.decoder.phase = Phase::Failed(error);
        }
        result
    }
}
