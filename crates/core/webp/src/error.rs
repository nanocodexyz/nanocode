use core::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebpError {
    Truncated,
    SeekBeforeStart,
    WebpSignature([u8; 4]),
    ChunkHeader([u8; 4]),
    ChunkMissing,
    ChunkSize,
    ImageTooLarge,
    ImageSizes,
    FrameOutsideImage,
    FramePixels,
    AlphaPreprocessing,
    AlphaCompression,
    LosslessSignature(u8),
    LosslessVersion(u8),
    ColorCacheBits(u8),
    HuffmanCode,
    Bitstream,
    Transform,
    LossyMagic([u8; 3]),
    LossyColorSpace(u8),
    NonKeyframe,
    PixelBytes { bytes: u64, max: u64 },
    PixelLength { expected: u64, actual: u64 },
    Dimensions { width: u32, height: u32 },
}

impl fmt::Display for WebpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("WebP data ends early"),
            Self::SeekBeforeStart => f.write_str("WebP chunk offset is before the start"),
            Self::WebpSignature(v) => write!(f, "invalid WebP signature: {v:x?}"),
            Self::ChunkHeader(v) => write!(f, "invalid WebP chunk header: {v:x?}"),
            Self::ChunkMissing => f.write_str("an expected WebP chunk is missing"),
            Self::ChunkSize => f.write_str("invalid WebP chunk size"),
            Self::ImageTooLarge => f.write_str("WebP image too large"),
            Self::ImageSizes => f.write_str("inconsistent WebP image sizes"),
            Self::FrameOutsideImage => f.write_str("WebP frame outside the canvas"),
            Self::FramePixels => f.write_str("WebP frame pixels do not match the frame size"),
            Self::AlphaPreprocessing => f.write_str("invalid WebP alpha preprocessing"),
            Self::AlphaCompression => f.write_str("invalid WebP alpha compression"),
            Self::LosslessSignature(v) => write!(f, "invalid lossless WebP signature: {v:x?}"),
            Self::LosslessVersion(v) => write!(f, "invalid lossless WebP version: {v}"),
            Self::ColorCacheBits(v) => write!(f, "invalid color cache bits: {v}"),
            Self::HuffmanCode => f.write_str("invalid Huffman code"),
            Self::Bitstream => f.write_str("corrupt WebP bitstream"),
            Self::Transform => f.write_str("invalid lossless WebP transform"),
            Self::LossyMagic(v) => write!(f, "invalid VP8 magic: {v:x?}"),
            Self::LossyColorSpace(v) => write!(f, "invalid VP8 color space: {v}"),
            Self::NonKeyframe => f.write_str("VP8 non-keyframe frames are not supported"),
            Self::PixelBytes { bytes, max } => {
                write!(f, "decoded WebP pixels take {bytes} bytes, above {max}")
            }
            Self::PixelLength { expected, actual } => {
                write!(f, "WebP pixels take {actual} bytes, expected {expected}")
            }
            Self::Dimensions { width, height } => {
                write!(f, "invalid WebP dimensions {width}x{height}")
            }
        }
    }
}

impl core::error::Error for WebpError {}
