use nanocode_compression::checksum::{adler32, crc32};
use nanocode_compression::inflate::{Inflate, InflateFlush, InflateStatus};

use crate::filter::{Filter, unfilter};
use crate::{Color, FormatError, PngError};

const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
const CHUNK_BUF: usize = 32 * 1024;
const ROWS_BUF: usize = 256 * 1024;
const SEEN_SBIT: u8 = 1 << 0;
const SEEN_PHYS: u8 = 1 << 1;
const SEEN_CHRM: u8 = 1 << 2;
const SEEN_GAMA: u8 = 1 << 3;
const SEEN_SRGB: u8 = 1 << 4;
const SEEN_ICCP: u8 = 1 << 5;
const ADAM7: [(u32, u32, u32, u32); 7] = [
    (8, 0, 8, 0),
    (8, 0, 8, 4),
    (8, 4, 4, 0),
    (4, 0, 4, 2),
    (4, 2, 2, 0),
    (2, 0, 2, 1),
    (2, 1, 1, 0),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RawColor {
    Grayscale = 0,
    Rgb = 2,
    Indexed = 3,
    GrayscaleAlpha = 4,
    Rgba = 6,
}

impl RawColor {
    const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Grayscale),
            2 => Some(Self::Rgb),
            3 => Some(Self::Indexed),
            4 => Some(Self::GrayscaleAlpha),
            6 => Some(Self::Rgba),
            _ => None,
        }
    }

    const fn samples(self) -> usize {
        match self {
            Self::Grayscale | Self::Indexed => 1,
            Self::GrayscaleAlpha => 2,
            Self::Rgb => 3,
            Self::Rgba => 4,
        }
    }

    const fn allows(self, bit_depth: u8) -> bool {
        match self {
            Self::Grayscale => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
            Self::Indexed => matches!(bit_depth, 1 | 2 | 4 | 8),
            Self::Rgb | Self::GrayscaleAlpha | Self::Rgba => matches!(bit_depth, 8 | 16),
        }
    }
}

#[derive(Clone, Copy)]
struct Layout {
    width: u32,
    height: u32,
    bit_depth: u8,
    color: RawColor,
    interlaced: bool,
}

impl Layout {
    fn checked_raw_row_bytes(samples: usize, bit_depth: u8, width: u32) -> Option<usize> {
        let bits = u64::from(width) * samples as u64 * u64::from(bit_depth);
        usize::try_from(1 + bits.div_ceil(8)).ok()
    }

    fn raw_row_bytes(self, width: u32) -> usize {
        Self::checked_raw_row_bytes(self.color.samples(), self.bit_depth, width)
            .expect("validated row size fits in usize")
    }

    const fn filter_stride(self) -> usize {
        (self.color.samples() * self.bit_depth as usize).div_ceil(8)
    }
}

struct Info {
    layout: Layout,
    palette: Option<Vec<u8>>,
    transparency: Option<Vec<u8>>,
    icc_profile: Option<Vec<u8>>,
    frame: Option<(u32, u32)>,
    seen: u8,
}

impl Info {
    fn new(layout: Layout) -> Self {
        Self {
            layout,
            palette: None,
            transparency: None,
            icc_profile: None,
            frame: None,
            seen: 0,
        }
    }

    fn mark_once(&mut self, bit: u8, chunk: [u8; 4]) -> Result<(), FormatError> {
        if self.seen & bit != 0 {
            return Err(FormatError::DuplicateChunk { chunk });
        }
        self.seen |= bit;
        Ok(())
    }

    const fn output_color(&self) -> Color {
        let trns = self.transparency.is_some();
        let deep = self.layout.bit_depth == 16;
        match (self.layout.color, trns, deep) {
            (RawColor::Grayscale, false, false) => Color::L8,
            (RawColor::Grayscale, false, true) => Color::L16,
            (RawColor::Grayscale, true, false) | (RawColor::GrayscaleAlpha, _, false) => Color::La8,
            (RawColor::Grayscale, true, true) | (RawColor::GrayscaleAlpha, _, true) => Color::La16,
            (RawColor::Rgb, false, false) | (RawColor::Indexed, false, _) => Color::Rgb8,
            (RawColor::Rgb, false, true) => Color::Rgb16,
            (RawColor::Rgb, true, false)
            | (RawColor::Indexed, true, _)
            | (RawColor::Rgba, _, false) => Color::Rgba8,
            (RawColor::Rgb, true, true) | (RawColor::Rgba, _, true) => Color::Rgba16,
        }
    }

    const fn output_row_bytes(&self, width: u32) -> usize {
        width as usize * self.output_color().bytes_per_pixel()
    }

    fn frame_size(&self) -> (u32, u32) {
        self.frame
            .unwrap_or((self.layout.width, self.layout.height))
    }
}

struct Budget {
    bytes: usize,
    chunk_capacity: usize,
}

impl Budget {
    const fn reserve(&mut self, bytes: usize) -> Result<(), PngError> {
        if self.bytes >= bytes {
            self.bytes -= bytes;
            Ok(())
        } else {
            Err(PngError::LimitsExceeded)
        }
    }

    fn read_chunk(&mut self, length: usize) -> Result<(), PngError> {
        let mut buffered = 0usize;
        while buffered < length {
            if buffered == self.chunk_capacity {
                let grow = self.bytes.saturating_sub(self.chunk_capacity).min(buffered);
                self.reserve(grow)?;
                self.chunk_capacity += grow;
                if grow == 0 {
                    return Err(PngError::LimitsExceeded);
                }
            }
            buffered += (length - buffered).min(self.chunk_capacity - buffered);
        }
        Ok(())
    }
}

fn take_arr<const N: usize, E>(bytes: &mut &[u8], err: E) -> Result<[u8; N], E> {
    let (head, rest) = bytes.split_first_chunk::<N>().ok_or(err)?;
    *bytes = rest;
    Ok(*head)
}

#[derive(Clone)]
struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], PngError> {
        let (head, rest) = self
            .0
            .split_at_checked(count)
            .ok_or(PngError::UnexpectedEnd)?;
        self.0 = rest;
        Ok(head)
    }

    fn word(&mut self) -> Result<[u8; 4], PngError> {
        take_arr(&mut self.0, PngError::UnexpectedEnd)
    }

    fn u32(&mut self) -> Result<u32, PngError> {
        self.word().map(u32::from_be_bytes)
    }
}

struct Fields<'a>(&'a [u8], [u8; 4]);

impl<'a> Fields<'a> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], FormatError> {
        take_arr(&mut self.0, FormatError::ChunkTooShort { chunk: self.1 })
    }

    fn u8(&mut self) -> Result<u8, FormatError> {
        self.take::<1>().map(|[b]| b)
    }

    fn u32(&mut self) -> Result<u32, FormatError> {
        self.take::<4>().map(u32::from_be_bytes)
    }
}

pub struct Png<'a> {
    cursor: Cursor<'a>,
    first: ([u8; 4], u32),
    info: Info,
    sequence: Option<u32>,
}

pub enum Samples {
    Eight(Vec<u8>),
    Sixteen(Vec<u16>),
}

fn check_crc(kind: [u8; 4], data_crc: u32, stored: u32) -> Result<(), PngError> {
    if data_crc == stored || kind[0] & 0x20 != 0 {
        Ok(())
    } else {
        Err(FormatError::CrcMismatch { chunk: kind }.into())
    }
}

fn next_seq(seq: &mut Option<u32>, number: u32, allow_first: bool) -> Result<(), FormatError> {
    let expected = match *seq {
        Some(prev) => prev.wrapping_add(1),
        None if allow_first => 0,
        None => return Err(FormatError::MissingFrameControl),
    };
    if number != expected {
        return Err(FormatError::SequenceOrder {
            expected,
            present: number,
        });
    }
    *seq = Some(number);
    Ok(())
}

impl<'a> Png<'a> {
    pub fn new(bytes: &'a [u8], memory_bytes_max: usize) -> Result<Self, PngError> {
        let mut cursor = Cursor(bytes);
        if cursor.take(4)? != &SIGNATURE[..4] || cursor.take(4)? != &SIGNATURE[4..] {
            return Err(FormatError::InvalidSignature.into());
        }
        let mut budget = Budget {
            bytes: memory_bytes_max,
            chunk_capacity: CHUNK_BUF,
        };
        let mut info: Option<Info> = None;
        let mut sequence = None;
        let mut frame_data_ready = false;
        loop {
            let length = cursor.u32()?;
            let kind = cursor.word()?;
            if info.is_none() && kind != *b"IHDR" {
                return Err(FormatError::ChunkBeforeHeader { chunk: kind }.into());
            }
            if kind == *b"fdAT" {
                if !frame_data_ready {
                    return Err(
                        FormatError::UnexpectedRestartOfDataChunkSequence { chunk: kind }.into(),
                    );
                }
                if length < 4 {
                    return Err(FormatError::FrameDataShorterThanFourBytes.into());
                }
            }
            if kind == *b"IDAT" || kind == *b"fdAT" {
                let png = Self {
                    cursor,
                    first: (kind, length),
                    info: info.expect("a header precedes every other chunk"),
                    sequence,
                };
                png.check_rows(&mut budget)?;
                return Ok(png);
            }
            let data = cursor.take(length as usize)?;
            budget.read_chunk(data.len())?;
            if !data.is_empty() {
                match &mut info {
                    None => info = Some(parse_header(data)?),
                    Some(known) => {
                        frame_data_ready |=
                            parse_chunk(kind, data, known, &mut budget, &mut sequence)?;
                    }
                }
            }
            check_crc(kind, crc32(crc32(0, &kind), data), cursor.u32()?)?;
            if kind == *b"IEND" {
                return Err(FormatError::MissingImageData.into());
            }
        }
    }

    fn check_rows(&self, budget: &mut Budget) -> Result<(), PngError> {
        let layout = self.info.layout;
        Layout::checked_raw_row_bytes(layout.color.samples(), layout.bit_depth, layout.width)
            .ok_or(PngError::LimitsExceeded)?;
        let color = self.info.output_color();
        let row = Layout::checked_raw_row_bytes(
            color.channels(),
            8 * color.bytes_per_sample() as u8,
            layout.width,
        )
        .ok_or(PngError::LimitsExceeded)?
            - 1;
        let height = usize::try_from(layout.height).map_err(|_| PngError::LimitsExceeded)?;
        row.checked_mul(height).ok_or(PngError::LimitsExceeded)?;
        budget.reserve(self.info.output_row_bytes(self.info.frame_size().0))
    }

    pub const fn width(&self) -> u32 {
        self.info.layout.width
    }

    pub const fn height(&self) -> u32 {
        self.info.layout.height
    }

    pub const fn color(&self) -> Color {
        self.info.output_color()
    }

    pub fn icc_profile(&self) -> Option<&[u8]> {
        self.info.icc_profile.as_deref()
    }

    pub fn decode(self) -> Result<Samples, PngError> {
        let Self {
            cursor,
            first,
            info,
            sequence,
        } = self;
        let mut stream = Stream::new(cursor, first, sequence)?;
        let color = info.output_color();
        let image_stride = info.output_row_bytes(info.layout.width);
        let mut output = vec![0u8; image_stride * info.layout.height as usize];
        let expand = Expand::new(&info)?;
        let (width, height) = info.frame_size();
        let stride = info.layout.filter_stride().max(1);
        let mut rows = Rows::default();
        if info.layout.interlaced {
            let bpp = color.bytes_per_pixel();
            let mut scratch = Vec::new();
            for (y_step, y_off, x_step, x_off) in ADAM7 {
                let pass_w = width.saturating_sub(x_off).div_ceil(x_step);
                let pass_h = height.saturating_sub(y_off).div_ceil(y_step);
                if pass_w == 0 {
                    continue;
                }
                rows.previous.clear();
                scratch.resize(info.output_row_bytes(pass_w), 0);
                for line in 0..pass_h {
                    let raw = rows.next(&mut stream, info.layout.raw_row_bytes(pass_w), stride)?;
                    expand.row(raw, &mut scratch);
                    let row_base = (y_step * line + y_off) as usize * image_stride;
                    for (i, pixel) in scratch.chunks_exact(bpp).enumerate() {
                        let at = row_base + (i * x_step as usize + x_off as usize) * bpp;
                        output[at..at + bpp].copy_from_slice(pixel);
                    }
                }
            }
        } else {
            let (row_bytes, raw_bytes) = (
                info.output_row_bytes(width),
                info.layout.raw_row_bytes(width),
            );
            for target in output.chunks_exact_mut(row_bytes).take(height as usize) {
                expand.row(rows.next(&mut stream, raw_bytes, stride)?, target);
            }
        }
        stream.finish()?;
        Ok(match color.bytes_per_sample() {
            1 => Samples::Eight(output),
            _ => Samples::Sixteen(
                output
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&p| u16::from_be_bytes(p))
                    .collect(),
            ),
        })
    }
}

fn parse_header(data: &[u8]) -> Result<Info, FormatError> {
    let mut f = Fields(data, *b"IHDR");
    let (width, height) = (f.u32()?, f.u32()?);
    if width == 0 || height == 0 {
        return Err(FormatError::InvalidDimensions);
    }
    let bit_depth = f.u8()?;
    if !matches!(bit_depth, 1 | 2 | 4 | 8 | 16) {
        return Err(FormatError::InvalidBitDepth(bit_depth));
    }
    let color_type = f.u8()?;
    let color = RawColor::from_byte(color_type).ok_or(FormatError::InvalidColorType(color_type))?;
    if !color.allows(bit_depth) {
        return Err(FormatError::InvalidColorBitDepth {
            color_type,
            bit_depth,
        });
    }
    match f.u8()? {
        0 => {}
        v => return Err(FormatError::UnknownCompressionMethod(v)),
    }
    match f.u8()? {
        0 => {}
        v => return Err(FormatError::UnknownFilterMethod(v)),
    }
    let interlaced = match f.u8()? {
        0 => false,
        1 => true,
        v => return Err(FormatError::UnknownInterlaceMethod(v)),
    };
    Ok(Info::new(Layout {
        width,
        height,
        bit_depth,
        color,
        interlaced,
    }))
}

fn parse_chunk(
    kind: [u8; 4],
    data: &[u8],
    info: &mut Info,
    budget: &mut Budget,
    sequence: &mut Option<u32>,
) -> Result<bool, PngError> {
    let mut f = Fields(data, kind);
    match &kind {
        b"IHDR" => return Err(FormatError::DuplicateChunk { chunk: kind }.into()),
        b"sBIT" => significant_bits(data, info, budget),
        b"PLTE" => {
            if info.palette.is_some() {
                return Err(FormatError::DuplicateChunk { chunk: kind }.into());
            }
            budget.reserve(data.len())?;
            info.palette = Some(data.to_vec());
        }
        b"tRNS" => transparency(data, info, budget)?,
        b"pHYs" => {
            info.mark_once(SEEN_PHYS, kind)?;
            f.take::<8>()?;
            let unit = f.u8()?;
            if unit > 1 {
                return Err(FormatError::InvalidUnit(unit).into());
            }
        }
        b"gAMA" => {
            info.mark_once(SEEN_GAMA, kind)?;
            f.take::<4>()?;
        }
        b"cHRM" => {
            info.mark_once(SEEN_CHRM, kind)?;
            f.take::<32>()?;
        }
        b"sRGB" => {
            info.mark_once(SEEN_SRGB, kind)?;
            let intent = f.u8()?;
            if intent > 3 {
                return Err(FormatError::InvalidRenderingIntent(intent).into());
            }
        }
        b"acTL" => {
            f.take::<8>()?;
        }
        b"fcTL" => {
            frame_control(&mut f, info, sequence)?;
            return Ok(true);
        }
        b"iCCP" if info.seen & SEEN_ICCP == 0 => {
            info.seen |= SEEN_ICCP;
            if let Some(profile) = icc_profile(data, budget.bytes)
                && budget.reserve(profile.len()).is_ok()
            {
                info.icc_profile = Some(profile);
            }
        }
        _ => {}
    }
    Ok(false)
}

fn significant_bits(data: &[u8], info: &mut Info, budget: &mut Budget) {
    if info.palette.is_some() || info.seen & SEEN_SBIT != 0 || budget.reserve(data.len()).is_err() {
        return;
    }
    let layout = info.layout;
    let (depth, expected) = if layout.color == RawColor::Indexed {
        (8, 3)
    } else {
        (layout.bit_depth, layout.color.samples())
    };
    if data.len() == expected && data.iter().all(|&bits| (1..=depth).contains(&bits)) {
        info.seen |= SEEN_SBIT;
    }
}

fn transparency(data: &[u8], info: &mut Info, budget: &mut Budget) -> Result<(), PngError> {
    if info.transparency.is_some() {
        return Err(FormatError::DuplicateChunk { chunk: *b"PLTE" }.into());
    }
    budget.reserve(data.len())?;
    let value = match info.layout.color {
        RawColor::Grayscale | RawColor::Rgb => {
            let channels = info.layout.color.samples();
            let expected = channels * 2;
            if data.len() < expected {
                return Err(FormatError::ShortPalette {
                    expected,
                    length: data.len(),
                }
                .into());
            }
            if info.layout.bit_depth < 16 {
                (0..channels).map(|i| data[i * 2 + 1]).collect()
            } else {
                data.to_vec()
            }
        }
        RawColor::Indexed => {
            if info.palette.is_none() {
                return Err(FormatError::BeforePalette { chunk: *b"tRNS" }.into());
            }
            data.to_vec()
        }
        color => {
            return Err(FormatError::TransparencyForColor {
                color_type: color as u8,
            }
            .into());
        }
    };
    info.transparency = Some(value);
    Ok(())
}

fn frame_control(
    f: &mut Fields<'_>,
    info: &mut Info,
    sequence: &mut Option<u32>,
) -> Result<(), PngError> {
    next_seq(sequence, f.u32()?, true)?;
    let (w, h, x, y) = (f.u32()?, f.u32()?, f.u32()?, f.u32()?);
    f.take::<4>()?;
    let (dispose, blend) = (f.u8()?, f.u8()?);
    if dispose > 2 {
        return Err(FormatError::InvalidDisposeOp(dispose).into());
    }
    if blend > 1 {
        return Err(FormatError::InvalidBlendOp(blend).into());
    }
    if w == 0 || h == 0 {
        return Err(FormatError::InvalidDimensions.into());
    }
    if info.layout.width.checked_sub(x).is_none_or(|r| w > r)
        || info.layout.height.checked_sub(y).is_none_or(|r| h > r)
    {
        return Err(FormatError::BadSubFrameBounds.into());
    }
    info.frame = Some((w, h));
    Ok(())
}

fn icc_profile(data: &[u8], bytes_max: usize) -> Option<Vec<u8>> {
    let keyword = data.iter().take(81).position(|&b| b == 0)?;
    if keyword == 0 {
        return None;
    }
    let (&method, compressed) = data.get(keyword + 1..)?.split_first()?;
    (method == 0)
        .then(|| inflate_checked(compressed, bytes_max))
        .flatten()
}

fn zlib_header_valid(first: u8, second: u8) -> bool {
    first & 0x0f == 8
        && first & 0xf0 <= 0x70
        && second & 0x20 == 0
        && (u16::from(first) << 8 | u16::from(second)).is_multiple_of(31)
}

fn inflate_step(
    inflate: &mut Inflate,
    input: &[u8],
    output: &mut [u8],
) -> Result<(usize, usize, bool), FormatError> {
    let (in0, out0) = (inflate.total_in(), inflate.total_out());
    let status = inflate
        .inflate(input, output, InflateFlush::NoFlush)
        .map_err(FormatError::inflate)?;
    let read = usize::try_from(inflate.total_in() - in0).expect("read fits in memory");
    let written = usize::try_from(inflate.total_out() - out0).expect("written fits in memory");
    Ok((read, written, status == InflateStatus::StreamEnd))
}

fn inflate_checked(input: &[u8], bytes_max: usize) -> Option<Vec<u8>> {
    let (&[first, second], mut body) = input.split_first_chunk::<2>()?;
    if !zlib_header_valid(first, second) {
        return None;
    }
    let mut inflate = Inflate::new(-15).expect("raw window bits are valid");
    let mut output = Vec::new();
    loop {
        let start = output.len();
        if start == bytes_max {
            return None;
        }
        output.resize(start + (bytes_max - start).min(CHUNK_BUF), 0);
        let (read, written, done) = inflate_step(&mut inflate, body, &mut output[start..]).ok()?;
        body = &body[read..];
        output.truncate(start + written);
        if done {
            break;
        }
        if read == 0 && written == 0 {
            return None;
        }
    }
    let (&trailer, _) = body.split_first_chunk::<4>()?;
    (adler32(1, &output) == u32::from_be_bytes(trailer)).then_some(output)
}

enum Phase {
    Header([u8; 2], usize),
    Body,
    Trailer(usize),
}

struct Stream<'a> {
    cursor: Cursor<'a>,
    kind: [u8; 4],
    chunk: &'a [u8],
    chunk_crc: u32,
    sequence: Option<u32>,
    flushed: bool,
    phase: Phase,
    inflate: Inflate,
}

impl<'a> Stream<'a> {
    fn new(
        cursor: Cursor<'a>,
        (kind, length): ([u8; 4], u32),
        sequence: Option<u32>,
    ) -> Result<Self, PngError> {
        let mut stream = Self {
            cursor,
            kind,
            chunk: &[],
            chunk_crc: 0,
            sequence,
            flushed: false,
            phase: Phase::Header([0; 2], 0),
            inflate: Inflate::new(-15).expect("raw window bits are valid"),
        };
        stream.open(length)?;
        Ok(stream)
    }

    fn open(&mut self, length: u32) -> Result<(), PngError> {
        let mut crc = crc32(0, &self.kind);
        let mut length = length as usize;
        if self.kind == *b"fdAT" {
            let word = self.cursor.word()?;
            crc = crc32(crc, &word);
            next_seq(&mut self.sequence, u32::from_be_bytes(word), false)?;
            length -= 4;
        }
        self.chunk = self.cursor.take(length)?;
        self.chunk_crc = crc32(crc, self.chunk);
        Ok(())
    }

    fn advance(&mut self) -> Result<(), PngError> {
        check_crc(self.kind, self.chunk_crc, self.cursor.u32()?)?;
        let length = self.cursor.u32()?;
        let kind = self.cursor.word()?;
        if kind != self.kind {
            self.flushed = true;
            return Ok(());
        }
        if kind == *b"fdAT" && length < 4 {
            return Err(FormatError::FrameDataShorterThanFourBytes.into());
        }
        self.open(length)
    }

    fn pull(&mut self, output: &mut [u8]) -> Result<usize, PngError> {
        let mut filled = 0;
        while filled < output.len() && !self.flushed {
            if self.chunk.is_empty() {
                self.advance()?;
                continue;
            }
            match &mut self.phase {
                Phase::Header(bytes, seen) => {
                    bytes[*seen] = self.chunk[0];
                    self.chunk = &self.chunk[1..];
                    *seen += 1;
                    if *seen == 2 {
                        if !zlib_header_valid(bytes[0], bytes[1]) {
                            return Err(FormatError::CorruptFlateStream("BadZlibHeader").into());
                        }
                        self.phase = Phase::Body;
                    }
                }
                Phase::Body => {
                    let (read, written, done) =
                        inflate_step(&mut self.inflate, self.chunk, &mut output[filled..])?;
                    assert!(
                        read > 0 || written > 0,
                        "inflate makes progress with input and room"
                    );
                    filled += written;
                    self.chunk = &self.chunk[read..];
                    if done {
                        self.phase = Phase::Trailer(0);
                    }
                }
                Phase::Trailer(seen) => {
                    *seen += self.chunk.len();
                    self.chunk = &[];
                }
            }
        }
        Ok(filled)
    }

    fn finish(&mut self) -> Result<(), PngError> {
        let mut discard = [0u8; 1024];
        while !self.flushed {
            self.pull(&mut discard)?;
        }
        match self.phase {
            Phase::Trailer(seen) if seen >= 4 => Ok(()),
            _ => Err(FormatError::CorruptFlateStream("InsufficientInput").into()),
        }
    }
}

#[derive(Default)]
struct Rows {
    data: Vec<u8>,
    start: usize,
    end: usize,
    previous: Vec<u8>,
}

impl Rows {
    fn next(
        &mut self,
        stream: &mut Stream<'_>,
        raw_bytes: usize,
        stride: usize,
    ) -> Result<&[u8], PngError> {
        if self.end - self.start < raw_bytes {
            self.data.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
            if self.data.len() < raw_bytes {
                self.data.resize(raw_bytes.max(ROWS_BUF), 0);
            }
            while self.end < raw_bytes {
                let filled = stream.pull(&mut self.data[self.end..])?;
                if filled == 0 {
                    return Err(FormatError::NoMoreImageData.into());
                }
                self.end += filled;
            }
        }
        let row = &mut self.data[self.start..self.start + raw_bytes];
        self.start += raw_bytes;
        let filter = Filter::from_byte(row[0]).ok_or(FormatError::UnknownFilterMethod(row[0]))?;
        let pixel_bytes = raw_bytes - 1;
        if self.previous.len() != pixel_bytes {
            self.previous.clear();
            self.previous.resize(pixel_bytes, 0);
        }
        unfilter(filter, stride, &self.previous, &mut row[1..]);
        self.previous.copy_from_slice(&row[1..]);
        Ok(&self.previous)
    }
}

enum Expand {
    Copy,
    Palette(Box<[[u8; 4]; 256]>, bool, u8),
    Gray(u8, Option<u8>),
    Transparent(usize, Vec<u8>),
}

impl Expand {
    fn new(info: &Info) -> Result<Self, PngError> {
        let layout = info.layout;
        let trns = info.transparency.as_deref();
        Ok(match layout.color {
            RawColor::Indexed => {
                let palette = info
                    .palette
                    .as_deref()
                    .ok_or(FormatError::PaletteRequired)?;
                Self::Palette(
                    palette_entries(palette, trns.unwrap_or(&[]))?,
                    trns.is_some(),
                    layout.bit_depth,
                )
            }
            RawColor::Grayscale if layout.bit_depth < 8 => {
                Self::Gray(layout.bit_depth, trns.map(|key| key[0]))
            }
            RawColor::Grayscale | RawColor::Rgb if trns.is_some() => Self::Transparent(
                usize::from(layout.bit_depth / 8) * layout.color.samples(),
                trns.expect("checked above").to_vec(),
            ),
            _ => Self::Copy,
        })
    }

    fn row(&self, raw: &[u8], output: &mut [u8]) {
        match self {
            Self::Copy => output.copy_from_slice(raw),
            Self::Palette(entries, true, depth) => {
                unpack::<4>(raw, output, *depth, |i, p| *p = entries[usize::from(i)]);
            }
            Self::Palette(entries, false, depth) => {
                unpack::<3>(raw, output, *depth, |i, p| {
                    let [r, g, b, _] = entries[usize::from(i)];
                    *p = [r, g, b];
                });
            }
            Self::Gray(depth, transparent) => {
                let scale = u8::MAX / (((1u16 << depth) - 1) as u8);
                match transparent {
                    None => unpack::<1>(raw, output, *depth, |v, p| p[0] = v * scale),
                    Some(key) => unpack::<2>(raw, output, *depth, |v, p| {
                        *p = [v * scale, if v == *key { 0 } else { 0xff }];
                    }),
                }
            }
            Self::Transparent(pixel_bytes, key) => match pixel_bytes {
                1 => keyed::<1, 2>(raw, output, key),
                2 => keyed::<2, 4>(raw, output, key),
                3 => keyed::<3, 4>(raw, output, key),
                6 => keyed::<6, 8>(raw, output, key),
                other => unreachable!("unexpected tRNS pixel size {other}"),
            },
        }
    }
}

fn unpack<const CHANNELS: usize>(
    input: &[u8],
    output: &mut [u8],
    bit_depth: u8,
    mut store: impl FnMut(u8, &mut [u8; CHANNELS]),
) {
    let pixels = output.as_chunks_mut::<CHANNELS>().0;
    if bit_depth == 8 {
        for (&value, pixel) in input.iter().zip(pixels) {
            store(value, pixel);
        }
        return;
    }
    let mask = ((1u16 << bit_depth) - 1) as u8;
    let depth_bits = bit_depth.trailing_zeros();
    let index_bits = 3 - depth_bits;
    let lane_mask = (1usize << index_bits) - 1;
    for (index, pixel) in pixels.iter_mut().enumerate() {
        let shift = 8 - (((index & lane_mask) + 1) << depth_bits);
        store((input[index >> index_bits] >> shift) & mask, pixel);
    }
}

fn keyed<const PIXEL: usize, const OUTPUT: usize>(raw: &[u8], output: &mut [u8], key: &[u8]) {
    let key = <[u8; PIXEL]>::try_from(key).ok();
    for (src, dst) in raw
        .as_chunks::<PIXEL>()
        .0
        .iter()
        .zip(output.as_chunks_mut::<OUTPUT>().0)
    {
        dst[..PIXEL].copy_from_slice(src);
        dst[PIXEL..].fill(if Some(*src) == key { 0 } else { 0xff });
    }
}

fn palette_entries(
    palette: &[u8],
    transparency: &[u8],
) -> Result<Box<[[u8; 4]; 256]>, FormatError> {
    let (chunks, rem) = palette.as_chunks::<3>();
    if !rem.is_empty() || chunks.len() > 256 {
        return Err(FormatError::PaletteTooLong {
            length: palette.len(),
        });
    }
    let mut entries = Box::new([[0, 0, 0, 0xff]; 256]);
    for (dst, &[r, g, b]) in entries.iter_mut().zip(chunks) {
        *dst = [r, g, b, 0xff];
    }
    if transparency.len() <= chunks.len() {
        for (dst, &a) in entries.iter_mut().zip(transparency) {
            dst[3] = a;
        }
    }
    Ok(entries)
}
