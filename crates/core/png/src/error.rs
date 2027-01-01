use std::fmt;

use nanocode_compression::inflate::InflateError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PngError {
    Format(FormatError),
    UnexpectedEnd,
    LimitsExceeded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatError {
    InvalidSignature,
    ChunkBeforeHeader { chunk: [u8; 4] },
    CrcMismatch { chunk: [u8; 4] },
    DuplicateChunk { chunk: [u8; 4] },
    BeforePalette { chunk: [u8; 4] },
    ShortPalette { expected: usize, length: usize },
    PaletteTooLong { length: usize },
    PaletteRequired,
    InvalidColorBitDepth { color_type: u8, bit_depth: u8 },
    TransparencyForColor { color_type: u8 },
    InvalidDimensions,
    InvalidBitDepth(u8),
    InvalidColorType(u8),
    InvalidDisposeOp(u8),
    InvalidBlendOp(u8),
    InvalidUnit(u8),
    InvalidRenderingIntent(u8),
    UnknownCompressionMethod(u8),
    UnknownFilterMethod(u8),
    UnknownInterlaceMethod(u8),
    BadSubFrameBounds,
    CorruptFlateStream(&'static str),
    NoMoreImageData,
    MissingImageData,
    MissingFrameControl,
    SequenceOrder { expected: u32, present: u32 },
    FrameDataShorterThanFourBytes,
    UnexpectedRestartOfDataChunkSequence { chunk: [u8; 4] },
    ChunkTooShort { chunk: [u8; 4] },
}

impl From<FormatError> for PngError {
    fn from(error: FormatError) -> Self {
        Self::Format(error)
    }
}

impl FormatError {
    pub(crate) const fn inflate(error: InflateError) -> Self {
        Self::CorruptFlateStream(error.as_str())
    }
}

struct Chunk<'a>(&'a [u8; 4]);

impl fmt::Display for Chunk<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for &byte in self.0 {
            write!(f, "{}", char::from(byte))?;
        }
        Ok(())
    }
}

impl fmt::Display for PngError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Format(error) => write!(f, "{error}"),
            Self::UnexpectedEnd => f.write_str("unexpected end of file"),
            Self::LimitsExceeded => f.write_str("limits are exceeded"),
        }
    }
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSignature => f.write_str("Invalid PNG signature."),
            Self::ChunkBeforeHeader { chunk } => {
                write!(f, "{} chunk appeared before IHDR chunk", Chunk(chunk))
            }
            Self::CrcMismatch { chunk } => {
                write!(f, "CRC error while decoding {} chunk.", Chunk(chunk))
            }
            Self::DuplicateChunk { chunk } => {
                write!(f, "Chunk {} must appear at most once.", Chunk(chunk))
            }
            Self::BeforePalette { chunk } => {
                write!(f, "Chunk {} is invalid before PLTE chunk.", Chunk(chunk))
            }
            Self::ShortPalette { expected, length } => {
                write!(
                    f,
                    "Not enough palette entries, expect {expected} got {length}."
                )
            }
            Self::PaletteTooLong { length } => write!(
                f,
                "Palette of {length} bytes is not a whole number of at most 256 entries."
            ),
            Self::PaletteRequired => f.write_str("Missing palette of indexed image."),
            Self::InvalidColorBitDepth {
                color_type,
                bit_depth,
            } => write!(
                f,
                "Invalid color/depth combination in header: {color_type}/{bit_depth}"
            ),
            Self::TransparencyForColor { color_type } => {
                write!(f, "Transparency chunk found for color type {color_type}.")
            }
            Self::InvalidDimensions => f.write_str("Invalid image dimensions"),
            Self::InvalidBitDepth(v) => write!(f, "Invalid bit depth {v}."),
            Self::InvalidColorType(v) => write!(f, "Invalid color type {v}."),
            Self::InvalidDisposeOp(v) => write!(f, "Invalid dispose op {v}."),
            Self::InvalidBlendOp(v) => write!(f, "Invalid blend op {v}."),
            Self::InvalidUnit(v) => write!(f, "Invalid physical pixel size unit {v}."),
            Self::InvalidRenderingIntent(v) => write!(f, "Invalid sRGB rendering intent {v}."),
            Self::UnknownCompressionMethod(v) => write!(f, "Unknown compression method {v}."),
            Self::UnknownFilterMethod(v) => write!(f, "Unknown filter method {v}."),
            Self::UnknownInterlaceMethod(v) => write!(f, "Unknown interlace method {v}."),
            Self::BadSubFrameBounds => f.write_str("Sub frame is out-of-bounds."),
            Self::CorruptFlateStream(msg) => write!(f, "Corrupt deflate stream. {msg}"),
            Self::NoMoreImageData => {
                f.write_str("IDAT or fDAT chunk does not have enough data for image.")
            }
            Self::MissingImageData => f.write_str("IDAT or fdAT chunk is missing."),
            Self::MissingFrameControl => f.write_str("fcTL chunk missing before fdAT chunk."),
            Self::SequenceOrder { expected, present } => {
                write!(
                    f,
                    "Sequence is not in order, expected #{expected} got #{present}."
                )
            }
            Self::FrameDataShorterThanFourBytes => f.write_str("fdAT chunk shorter than 4 bytes"),
            Self::UnexpectedRestartOfDataChunkSequence { chunk } => {
                write!(f, "Unexpected restart of {} chunk sequence", Chunk(chunk))
            }
            Self::ChunkTooShort { chunk } => write!(f, "Chunk is too short: {}", Chunk(chunk)),
        }
    }
}

impl std::error::Error for PngError {}
