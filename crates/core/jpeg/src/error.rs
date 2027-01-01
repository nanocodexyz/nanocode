use core::fmt;

use crate::marker::Marker;

pub(crate) fn ensure(ok: bool, err: JpegError) -> Result<(), JpegError> {
    if ok { Ok(()) } else { Err(err) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComponentPosition {
    Y,
    Cb,
    Cr,
    Q,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ColorSpace {
    Rgb,
    YCbCr,
    Luma,
    Ycck,
    Cmyk,
}

impl ColorSpace {
    pub(crate) const fn components(self) -> usize {
        match self {
            Self::Luma => 1,
            Self::Rgb | Self::YCbCr => 3,
            Self::Ycck | Self::Cmyk => 4,
        }
    }
}

impl fmt::Debug for ColorSpace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Rgb => "RGB",
            Self::YCbCr => "YCbCr",
            Self::Luma => "Luma",
            Self::Ycck => "YCCK",
            Self::Cmyk => "CMYK",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableClass {
    Dc,
    Ac,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JpegError {
    NoMoreBytes,
    IllegalMagicBytes(u16),
    UnknownMarkerLength(u16),
    MarkerLength(u16),
    PrematureEndOfImage,
    UnsupportedMarker(Marker),
    RestartIntervalLength,
    HuffmanLength,
    HuffmanIndex(usize),
    HuffmanClass(u8),
    ExhaustedData,
    HuffmanSymbolCount,
    HuffmanTableLength {
        symbols: i32,
        length: i32,
    },
    ShortSymbols,
    HuffmanTable,
    HuffmanDefinition,
    QuantizationLength,
    QuantizationTableBytes {
        left: u16,
        needed: usize,
    },
    QuantizationPrecision(usize),
    QuantizationPosition(usize),
    SecondFrame,
    Precision(u8),
    ZeroDimension,
    ZeroComponents,
    FrameLength {
        expected: u16,
        length: u16,
    },
    ShortComponent,
    ComponentPosition(u8),
    QuantizationNumber(u8),
    HorizontalSample(usize),
    VerticalSample(usize),
    ScanLength(u16),
    ScanComponents(u8),
    ScanBeforeFrame,
    DuplicateScanComponent(u8),
    ScanComponentId {
        id: u8,
        count: usize,
    },
    SpectralEnd(u8),
    SpectralStart(u8),
    SuccessiveHigh {
        previous_low: u8,
    },
    SuccessiveLow(u8),
    App13Length,
    App14Length,
    AdobeTransform(u8),
    MissingHuffmanSlot {
        class: TableClass,
        component: ComponentPosition,
    },
    MissingHuffmanTable {
        class: TableClass,
        component: ComponentPosition,
    },
    RestartMarker(Marker),
    MissingQuantizationTable(ComponentPosition),
    ComponentCount {
        expected: usize,
        found: usize,
    },
    HuffmanCode(i32),
    RefineCode,
    ColorConversion {
        input: ColorSpace,
        output: ColorSpace,
    },
    MarkerMissing,
    TooManyScans(usize),
    UnknownMarker(u8),
    ScanCount {
        scans: u8,
        components: usize,
    },
    MergedScan,
    MergedInterleavedScan,
    ScanComponentMissing(usize),
    ProgressiveDcTable,
    HuffmanSlot(usize),
    HuffmanTableMissing(usize),
    InvalidImage,
    InvalidSlice,
    LayoutOutOfBounds,
    RestartAtEnd,
    Allocation,
    PixelBytes {
        bytes: u64,
        max: u64,
    },
    Dimensions {
        width: u32,
        height: u32,
    },
    IccProfileTooLarge(usize),
    PixelLength {
        expected: u64,
        actual: usize,
    },
    Quality(u8),
}

impl JpegError {
    const fn quoted_str(&self) -> Option<&'static str> {
        use JpegError::*;
        Some(match self {
            NoMoreBytes => "No more bytes",
            PrematureEndOfImage => "Premature End of image",
            RestartIntervalLength => "Bad DRI length, Corrupt JPEG",
            HuffmanLength => "Invalid Huffman length in image",
            HuffmanSymbolCount => "Encountered Huffman table with excessive length in DHT",
            ShortSymbols => {
                "Could not read symbols into the buffer\\nCould not read into the whole buffer"
            }
            HuffmanDefinition => "Bogus Huffman table definition",
            QuantizationLength => "Invalid DQT length. Length should be greater than 2",
            ShortComponent => {
                "Could not read component data\\nCould not read into the whole buffer"
            }
            ScanBeforeFrame => "Error decoding SOF Marker, Number of components cannot be zero.",
            App13Length => "Too small APP13 length",
            App14Length => "Too short of a length for App14 segment",
            MarkerMissing => "Marker missing where expected",
            MergedScan => "Can't merge DC and AC corrupt jpeg",
            ProgressiveDcTable => "Huffman table at index  {} not initialized",
            InvalidImage => "Invalid image",
            InvalidSlice => "Invalid slice , would panic, invalid image",
            _ => return None,
        })
    }

    const fn plain_str(&self) -> Option<&'static str> {
        use JpegError::*;
        Some(match self {
            ExhaustedData => "Exhausted data in the image",
            HuffmanTable => "Error decoding huffman values: Bad Huffman Table",
            SecondFrame => "Error parsing SOF segment. Reason:Two Start of Frame Markers",
            ZeroDimension => "Image width or height is set to zero, cannot continue",
            ZeroComponents => {
                "Error parsing SOF segment. Reason:Number of components cannot be zero."
            }
            RefineCode => "Error decoding huffman values: Bad Huffman code, corrupt JPEG?",
            MergedInterleavedScan => {
                "Error decoding huffman values: Can't merge dc and AC corrupt jpeg"
            }
            LayoutOutOfBounds => {
                "the sampling factors and scans of the image do not fit its component buffers"
            }
            Allocation => "the decoder's buffers for this image could not be allocated",
            RestartAtEnd => "the image ends after a restart marker that follows a progressive scan",
            _ => return None,
        })
    }
}

impl fmt::Display for JpegError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use JpegError::*;
        if let Some(m) = self.quoted_str() {
            return write!(f, "\"{m}\"");
        }
        if let Some(m) = self.plain_str() {
            return f.write_str(m);
        }
        let h = "Error decoding huffman values: ";
        let q = "Error parsing DQT segment. Reason:";
        let s = "Error parsing SOS Segment. Reason:";
        let r = "Error parsing SOF segment. Reason:";
        let cn = |c: TableClass| if c == TableClass::Dc { "DC" } else { "AC" };
        match self {
            UnknownMarkerLength(l) => write!(f, "\"Found a marker with invalid length : {l}\""),
            MarkerLength(l) => write!(f, "\"Found a marker with invalid length:{l}\\n\""),
            UnsupportedMarker(m) => write!(
                f,
                "\"Parsing of the following header `{m:?}` is not supported,cannot continue\""
            ),
            ComponentPosition(p) => write!(
                f,
                "\"Unknown component id found,{p}, expected value between 1 and 4\""
            ),
            QuantizationNumber(n) => write!(
                f,
                "\"Too large quantization number :{n}, expected value between 0 and 4\""
            ),
            HorizontalSample(v) => write!(
                f,
                "\"Horizontal sample is not a power of two({v}) cannot decode\""
            ),
            VerticalSample(v) => write!(
                f,
                "\"Vertical sub-sample is not power of two({v}) cannot decode\""
            ),
            AdobeTransform(t) => write!(f, "\"Unknown Adobe colorspace {t}\""),
            ComponentCount {
                expected: e,
                found: n,
            } => write!(f, "\" Expected {e} number of components but found {n}\""),
            HuffmanCode(c) => write!(f, "\"Bad Huffman Code 0x{c:X}, corrupt JPEG\""),
            ColorConversion {
                input: i,
                output: o,
            } => write!(
                f,
                "\"Unimplemented colorspace mapping from {i:?} to {o:?}\""
            ),
            TooManyScans(n) => write!(f, "\"Too many scans, exceeded limit of {n}\""),
            UnknownMarker(b) => write!(f, "\"Unknown marker 0xFF{b:X}\""),
            ScanCount {
                scans: n,
                components: c,
            } => write!(
                f,
                "\"Number of scans {n} cannot be greater than number of components, {c}\""
            ),
            ScanComponentMissing(c) => write!(f, "\"Cannot find component {c}, corrupt image\""),
            HuffmanSlot(i) => write!(f, "\"No huffman table for component:{i}\""),
            HuffmanTableMissing(i) => write!(f, "\"Huffman table at index  {i} not initialized\""),
            IllegalMagicBytes(b) => write!(f, "Error parsing image. Illegal start bytes:{b:X}"),
            HuffmanIndex(i) => write!(f, "{h}Invalid DHT index {i}, expected between 0 and 3"),
            HuffmanClass(c) => write!(f, "{h}Invalid DHT position {c}, should be 0 or 1"),
            HuffmanTableLength {
                symbols: n,
                length: l,
            } => write!(
                f,
                "{h}Excessive Huffman table of length {n} found when header length is {l}"
            ),
            QuantizationTableBytes { left: l, needed: n } => write!(
                f,
                "{q}Invalid QT table bytes left :{l}. Too small to construct a valid qt table which should be {n} long"
            ),
            QuantizationPrecision(p) => write!(
                f,
                "{q}Expected QT precision value of either 0 or 1, found {p}"
            ),
            QuantizationPosition(p) => write!(
                f,
                "{q}Too large table position for QT :{p}, expected between 0 and 3"
            ),
            Precision(p) => write!(
                f,
                "{r}The library can only parse 8-bit images, the image has {p} bits of precision"
            ),
            FrameLength {
                expected: e,
                length: l,
            } => write!(
                f,
                "{r}Length of start of frame differs from expected {e},value is {l}"
            ),
            ScanLength(l) => write!(f, "{s}Bad SOS length {l},corrupt jpeg"),
            ScanComponents(n) => write!(
                f,
                "{s}Number of components in start of scan should be less than 3 but more than 0. Found {n}"
            ),
            DuplicateScanComponent(id) => {
                write!(f, "{r}Duplicate ID {id} seen twice in the same component")
            }
            ScanComponentId { id, count } => write!(
                f,
                "{r}Invalid component id {id}, expected a value between 0 and {count}"
            ),
            SpectralEnd(v) => write!(f, "{s}Invalid Se parameter {v}, range should be 0-63"),
            SpectralStart(v) => write!(f, "{s}Invalid Ss parameter {v}, range should be 0-63"),
            SuccessiveHigh { previous_low: v } => {
                write!(f, "{s}Invalid Ah parameter {v}, range should be 0-13")
            }
            SuccessiveLow(v) => write!(f, "{s}Invalid Al parameter {v}, range should be 0-13"),
            MissingHuffmanSlot {
                class,
                component: c,
            } => write!(f, "{h}No Huffman {} table for component {c:?} ", cn(*class)),
            MissingHuffmanTable {
                class,
                component: c,
            } => write!(f, "{h}No {} table for component {c:?}", cn(*class)),
            RestartMarker(m) => write!(
                f,
                "Error in decoding MCU. Reason Marker {m:?} found in bitstream, possibly corrupt jpeg"
            ),
            MissingQuantizationTable(c) => {
                write!(f, "{q}No quantization table for component {c:?}")
            }
            PixelBytes { bytes: b, max: m } => write!(
                f,
                "decoded pixels take {b} bytes, more than the {m} allowed"
            ),
            Dimensions {
                width: w,
                height: h,
            } => write!(
                f,
                "a {w}x{h} image exceeds the 65535 pixel limit of JPEG dimensions"
            ),
            IccProfileTooLarge(b) => write!(
                f,
                "an ICC profile of {b} bytes exceeds the 255 APP2 segments JPEG can hold"
            ),
            PixelLength {
                expected: e,
                actual: a,
            } => write!(
                f,
                "pixel buffer holds {a} bytes where the dimensions need {e}"
            ),
            Quality(v) => write!(f, "JPEG quality {v} is outside 1 to 100"),
            _ => unreachable!(),
        }
    }
}

impl core::error::Error for JpegError {}
