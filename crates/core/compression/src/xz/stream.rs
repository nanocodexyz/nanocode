use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt;

use super::container::{AloneDecoder, AloneEncoder, AutoDecoder, StreamDecoder, StreamEncoder};
use super::filter;
use super::lzma_dec;
use super::lzma_enc::{self, LzmaState};

pub const FILTER_ID_LZMA1: u64 = 0x4000_0000_0000_0001;
pub const FILTER_ID_LZMA2: u64 = 0x21;
pub const FILTER_ID_DELTA: u64 = 0x03;
pub const FILTER_ID_X86: u64 = 0x04;
pub const FILTER_ID_POWERPC: u64 = 0x05;
pub const FILTER_ID_IA64: u64 = 0x06;
pub const FILTER_ID_ARM: u64 = 0x07;
pub const FILTER_ID_ARMTHUMB: u64 = 0x08;
pub const FILTER_ID_SPARC: u64 = 0x09;
pub const FILTER_ID_ARM64: u64 = 0x0A;
pub const FILTER_ID_RISCV: u64 = 0x0B;

pub const PRESET_DEFAULT: u32 = 6;
pub const PRESET_LEVEL_MASK: u32 = 0x1F;
pub const PRESET_EXTREME: u32 = 1 << 31;
pub const LC_DEFAULT: u32 = 3;
pub const LP_DEFAULT: u32 = 0;
pub const PB_DEFAULT: u32 = 2;

const PRESET_DICT_POWERS: [u32; 10] = [18, 20, 21, 22, 22, 23, 23, 24, 25, 26];
const PRESET_FAST_DEPTHS: [u32; 4] = [4, 8, 24, 48];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Fast,
    Normal,
}

impl Mode {
    pub const fn id(self) -> u32 {
        match self {
            Self::Fast => 1,
            Self::Normal => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchFinder {
    HashChain3,
    HashChain4,
    BinaryTree2,
    BinaryTree3,
    BinaryTree4,
}

impl MatchFinder {
    pub const fn id(self) -> u32 {
        match self {
            Self::HashChain3 => 0x03,
            Self::HashChain4 => 0x04,
            Self::BinaryTree2 => 0x12,
            Self::BinaryTree3 => 0x13,
            Self::BinaryTree4 => 0x14,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LzmaOptions {
    pub dict_size: u32,
    pub lc: u32,
    pub lp: u32,
    pub pb: u32,
    pub mode: Mode,
    pub nice_len: u32,
    pub match_finder: MatchFinder,
    pub depth: u32,
}

impl LzmaOptions {
    pub const fn preset(preset: u32) -> Result<Self, Error> {
        let level = preset & PRESET_LEVEL_MASK;
        let flags = preset & !PRESET_LEVEL_MASK;
        if level > 9 || flags & !PRESET_EXTREME != 0 {
            return Err(Error::Options);
        }
        let mut options = Self {
            dict_size: 1 << PRESET_DICT_POWERS[level as usize],
            lc: LC_DEFAULT,
            lp: LP_DEFAULT,
            pb: PB_DEFAULT,
            mode: if level <= 3 { Mode::Fast } else { Mode::Normal },
            nice_len: match level {
                0 | 1 => 128,
                2 | 3 => 273,
                4 => 16,
                5 => 32,
                _ => 64,
            },
            match_finder: match level {
                0 => MatchFinder::HashChain3,
                1..=3 => MatchFinder::HashChain4,
                _ => MatchFinder::BinaryTree4,
            },
            depth: if level <= 3 {
                PRESET_FAST_DEPTHS[level as usize]
            } else {
                0
            },
        };
        if flags & PRESET_EXTREME != 0 {
            options.mode = Mode::Normal;
            options.match_finder = MatchFinder::BinaryTree4;
            if level == 3 || level == 5 {
                options.nice_len = 192;
                options.depth = 0;
            } else {
                options.nice_len = 273;
                options.depth = 512;
            }
        }
        Ok(options)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    None,
    Crc32,
    Crc64,
    Sha256,
}

impl Check {
    pub const fn id(self) -> u32 {
        match self {
            Self::None => 0,
            Self::Crc32 => 1,
            Self::Crc64 => 4,
            Self::Sha256 => 10,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BcjArchitecture {
    X86,
    PowerPc,
    Ia64,
    Arm,
    ArmThumb,
    Sparc,
    Arm64,
    RiscV,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    Lzma1(LzmaOptions),
    Lzma2(LzmaOptions),
    Delta {
        distance: u32,
    },
    Bcj {
        architecture: BcjArchitecture,
        start_offset: u32,
    },
}

impl Filter {
    pub(crate) const fn is_lzma(&self) -> bool {
        matches!(self, Self::Lzma1(_) | Self::Lzma2(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Run,
    Finish,
    SyncFlush,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    StreamEnd,
    GetCheck,
    NoCheck,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Memory,
    MemoryLimit,
    Format,
    Options,
    Data,
    Program,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Memory => "cannot allocate memory",
            Self::MemoryLimit => "memory usage limit was reached",
            Self::Format => "file format not recognized",
            Self::Options => "invalid or unsupported options",
            Self::Data => "data is corrupt",
            Self::Program => "the stream was used in an invalid sequence",
        })
    }
}

#[must_use]
pub const fn check_is_supported(check_id: u32) -> bool {
    matches!(check_id, 0 | 1 | 4 | 10)
}

pub(crate) trait Code: Send + Sync {
    fn code(
        &mut self,
        input: &[u8],
        input_position: &mut usize,
        output: &mut [u8],
        output_position: &mut usize,
        action: Action,
    ) -> Result<Status, Error>;

    fn lzma_state(&self) -> Option<LzmaState> {
        None
    }
}

pub(crate) type Coder = Box<dyn Code>;

pub(crate) fn buffer_copy(
    input: &[u8],
    input_position: &mut usize,
    output: &mut [u8],
    output_position: &mut usize,
) -> usize {
    assert!(*input_position <= input.len());
    assert!(*output_position <= output.len());
    let count = (input.len() - *input_position).min(output.len() - *output_position);
    output[*output_position..*output_position + count]
        .copy_from_slice(&input[*input_position..*input_position + count]);
    *input_position += count;
    *output_position += count;
    count
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sequence {
    Run,
    Finish { input_remaining: usize },
    Flush { input_remaining: usize },
    End,
    Failed,
}

pub struct Stream {
    coder: Coder,
    flushable: bool,
    sequence: Sequence,
    total_in: u64,
    total_out: u64,
}

impl Stream {
    pub(crate) fn new(coder: Coder) -> Self {
        Self {
            coder,
            flushable: false,
            sequence: Sequence::Run,
            total_in: 0,
            total_out: 0,
        }
    }

    pub fn easy_encoder(preset: u32, check: Check) -> Result<Self, Error> {
        Self::stream_encoder(&[Filter::Lzma2(LzmaOptions::preset(preset)?)], check)
    }

    pub fn stream_encoder(filters: &[Filter], check: Check) -> Result<Self, Error> {
        Ok(Self::new(Box::new(StreamEncoder::new(filters, check)?)))
    }

    pub fn alone_encoder(options: &LzmaOptions) -> Result<Self, Error> {
        Ok(Self::new(Box::new(AloneEncoder::new(options)?)))
    }

    #[must_use]
    pub fn auto_decoder(memlimit: u64) -> Self {
        Self::new(Box::new(AutoDecoder::new(memlimit)))
    }

    #[must_use]
    pub fn stream_decoder(memlimit: u64) -> Self {
        Self::new(Box::new(StreamDecoder::new(memlimit)))
    }

    #[must_use]
    pub fn alone_decoder(memlimit: u64) -> Self {
        Self::new(Box::new(AloneDecoder::new(memlimit, false)))
    }

    pub fn raw_encoder(filters: &[Filter]) -> Result<Self, Error> {
        let mut stream = filter::raw_encoder(filters).map(Self::new)?;
        stream.flushable = matches!(filters, [Filter::Lzma2(_)]);
        Ok(stream)
    }

    pub fn lzma2_resumed(
        options: &LzmaOptions,
        window: &[u8],
        position: u64,
        state: Option<&LzmaState>,
    ) -> Result<Self, Error> {
        let mut stream = Self::new(lzma_enc::lzma2_resumed(options, window, position, state)?);
        stream.flushable = true;
        Ok(stream)
    }

    pub fn lzma2_primed_decoder(options: &LzmaOptions, window: &[u8]) -> Result<Self, Error> {
        lzma_dec::lzma2_decoder_primed(options, window).map(Self::new)
    }

    #[must_use]
    pub fn lzma_state(&self) -> Option<LzmaState> {
        match self.sequence {
            Sequence::Run => self.coder.lzma_state(),
            _ => None,
        }
    }

    pub fn raw_decoder(filters: &[Filter]) -> Result<Self, Error> {
        filter::raw_decoder(filters).map(Self::new)
    }

    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: Action,
    ) -> Result<Status, Error> {
        if action == Action::SyncFlush && !self.flushable {
            return Err(Error::Program);
        }
        match (self.sequence, action) {
            (Sequence::Run, _) => {}
            (Sequence::Finish { input_remaining }, Action::Finish)
            | (Sequence::Flush { input_remaining }, Action::SyncFlush)
                if input_remaining == input.len() => {}
            (Sequence::End, _) => return Ok(Status::StreamEnd),
            _ => return Err(Error::Program),
        }
        let (mut input_position, mut output_position) = (0, 0);
        let result = self.coder.code(
            input,
            &mut input_position,
            output,
            &mut output_position,
            action,
        );
        assert!(input_position <= input.len() && output_position <= output.len());
        self.total_in += input_position as u64;
        self.total_out += output_position as u64;
        self.sequence = match (&result, action) {
            (Ok(Status::StreamEnd), Action::SyncFlush) => Sequence::Run,
            (Ok(Status::StreamEnd), _) => Sequence::End,
            (Ok(_) | Err(Error::MemoryLimit), Action::Run) => Sequence::Run,
            (Ok(_) | Err(Error::MemoryLimit), Action::Finish) => Sequence::Finish {
                input_remaining: input.len() - input_position,
            },
            (Ok(_) | Err(Error::MemoryLimit), Action::SyncFlush) => Sequence::Flush {
                input_remaining: input.len() - input_position,
            },
            (Err(_), _) => Sequence::Failed,
        };
        result
    }

    pub fn process_vec(
        &mut self,
        input: &[u8],
        output: &mut Vec<u8>,
        action: Action,
    ) -> Result<Status, Error> {
        let length = output.len();
        output.resize(output.capacity(), 0);
        let total_out = self.total_out;
        let result = self.process(input, &mut output[length..], action);
        output.truncate(length + (self.total_out - total_out) as usize);
        result
    }

    #[must_use]
    pub const fn total_in(&self) -> u64 {
        self.total_in
    }

    #[must_use]
    pub const fn total_out(&self) -> u64 {
        self.total_out
    }
}
