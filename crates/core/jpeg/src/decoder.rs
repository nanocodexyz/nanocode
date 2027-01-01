use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::bitstream::UNZIGZAG;
use crate::error::{ColorSpace, ComponentPosition, JpegError as E, ensure};
use crate::huffman::HuffmanTable;
use crate::marker::Marker;
use crate::process::SampleRatio;
use crate::{Color, Header};

pub(crate) const COMPONENTS_MAX: usize = 4;

#[derive(Default)]
pub(crate) struct ByteReader<'a> {
    bytes: &'a [u8],
    pub(crate) pos: usize,
}

impl<'a> ByteReader<'a> {
    pub(crate) const fn skip(&mut self, n: usize) {
        self.pos = self.pos.wrapping_add(n);
    }
    pub(crate) const fn rewind(&mut self, n: usize) {
        self.pos = self.pos.saturating_sub(n);
    }
    pub(crate) const fn has(&self, n: usize) -> bool {
        self.pos.saturating_add(n) <= self.bytes.len()
    }
    pub(crate) const fn eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }
    pub(crate) fn peek(&self, n: usize) -> Option<&'a [u8]> {
        self.bytes.get(self.pos..self.pos.checked_add(n)?)
    }

    pub(crate) fn read_u8(&mut self) -> Result<u8, E> {
        let b = *self.bytes.get(self.pos).ok_or(E::NoMoreBytes)?;
        self.pos += 1;
        Ok(b)
    }

    pub(crate) fn read_u8_z(&mut self) -> u8 {
        self.read_u8().unwrap_or(0)
    }

    pub(crate) fn read_u16(&mut self) -> Result<u16, E> {
        let b: [u8; 2] = self
            .peek(2)
            .and_then(|s| s.try_into().ok())
            .ok_or(E::NoMoreBytes)?;
        self.pos += 2;
        Ok(u16::from_be_bytes(b))
    }

    pub(crate) fn read_u32(&mut self) -> Option<u32> {
        let b: [u8; 4] = self.peek(4)?.try_into().ok()?;
        self.pos += 4;
        Some(u32::from_be_bytes(b))
    }

    pub(crate) fn read_exact(&mut self, buf: &mut [u8]) -> Option<()> {
        let avail = &self.bytes[self.pos..];
        let n = buf.len().min(avail.len());
        buf[..n].copy_from_slice(&avail[..n]);
        self.pos += n;
        (n == buf.len()).then_some(())
    }
}

#[derive(Default)]
pub(crate) struct Component {
    pub(crate) idx: u8,
    pub(crate) id: u8,
    pub(crate) v_sample: usize,
    pub(crate) h_sample: usize,
    pub(crate) dc_table: usize,
    pub(crate) ac_table: usize,
    pub(crate) q_num: u8,
    pub(crate) dc_pred: i32,
    pub(crate) stride: usize,
    pub(crate) needed: bool,
    pub(crate) samples: Vec<i16>,
    pub(crate) upsampled: Vec<i16>,
    pub(crate) row_up: Vec<i16>,
    pub(crate) row: Vec<i16>,
    pub(crate) first_row: Vec<i16>,
    pub(crate) ratio: SampleRatio,
    pub(crate) row_factor: usize,
}

impl Component {
    pub(crate) const fn position(&self) -> ComponentPosition {
        match self.idx {
            0 => ComponentPosition::Y,
            1 => ComponentPosition::Cb,
            2 => ComponentPosition::Cr,
            _ => ComponentPosition::Q,
        }
    }
}

#[derive(Default)]
pub(crate) struct Scan {
    pub(crate) start: u8,
    pub(crate) end: u8,
    pub(crate) ah: u8,
    pub(crate) al: u8,
    pub(crate) count: u8,
    pub(crate) order: [usize; COMPONENTS_MAX],
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) quant: [Option<[i32; 64]>; COMPONENTS_MAX],
    pub(crate) dc: [Option<Box<HuffmanTable>>; COMPONENTS_MAX],
    pub(crate) ac: [Option<Box<HuffmanTable>>; COMPONENTS_MAX],
    pub(crate) components: Vec<Component>,
    pub(crate) h_max: usize,
    pub(crate) v_max: usize,
    pub(crate) mcu_cols: usize,
    pub(crate) mcu_rows: usize,
    pub(crate) interleaved: bool,
    pub(crate) ratio: SampleRatio,
    pub(crate) row_factor: usize,
    pub(crate) progressive: bool,
    pub(crate) scan: Scan,
    pub(crate) restart_interval: usize,
    pub(crate) todo: usize,
    pub(crate) exif: Option<Vec<u8>>,
    pub(crate) icc_chunks: Vec<(u8, u8, Vec<u8>)>,
    pub(crate) motion_jpeg: bool,
}

pub(crate) struct Decoder<'a> {
    pub(crate) reader: ByteReader<'a>,
    pub(crate) s: State,
    pub(crate) input: ColorSpace,
    pub(crate) output: ColorSpace,
}

impl<'a> Decoder<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self {
            reader: ByteReader { bytes, pos: 0 },
            s: State {
                h_max: 1,
                v_max: 1,
                row_factor: 1,
                todo: 0x7FFF_FFFF,
                ..Default::default()
            },
            input: ColorSpace::YCbCr,
            output: ColorSpace::Rgb,
        }
    }

    pub(crate) fn header(&self) -> Header {
        let color = if self.output == ColorSpace::Luma {
            Color::Luma
        } else {
            Color::Rgb
        };
        Header {
            width: u32::from(self.s.width),
            height: u32::from(self.s.height),
            color,
        }
    }

    pub(crate) fn icc_profile(&self) -> Option<Vec<u8>> {
        let n = self.s.icc_chunks.len();
        if n == 0 || n >= 255 {
            return None;
        }
        let mut slots: [Option<&[u8]>; 256] = [None; 256];
        for (seq, total, data) in &self.s.icc_chunks {
            if usize::from(*total) != n || *seq == 0 || slots[usize::from(*seq)].is_some() {
                return None;
            }
            slots[usize::from(*seq)] = Some(data);
        }
        slots[1..=n].iter().try_fold(Vec::new(), |mut p, s| {
            p.extend_from_slice((*s)?);
            Some(p)
        })
    }

    pub(crate) fn parse_headers(&mut self) -> Result<(), E> {
        let magic = self.reader.read_u16()?;
        ensure(magic == 0xFFD8, E::IllegalMagicBytes(magic))?;
        let mut last = 0_u8;
        loop {
            let mut b = self.reader.read_u8()?;
            while last == 0xFF && (b == 0xFF || b == 0) {
                (last, b) = (b, self.reader.read_u8()?);
            }
            if last == 0xFF {
                if let Some(m) = Marker::from_byte(b) {
                    self.parse_marker(m)?;
                    if m == Marker::StartOfScan {
                        return Ok(());
                    }
                } else {
                    self.skip_segment(E::UnknownMarkerLength)?;
                }
            }
            last = b;
        }
    }

    fn skip_segment(&mut self, err: fn(u16) -> E) -> Result<(), E> {
        let len = self.reader.read_u16()?;
        ensure(len >= 2, err(len))?;
        self.reader.skip(usize::from(len - 2));
        Ok(())
    }

    fn seg_len(&mut self) -> Result<usize, E> {
        let len = usize::from(self.reader.read_u16().unwrap_or(0));
        ensure(len >= 2 && self.reader.has(len - 2), E::ExhaustedData)?;
        Ok(len)
    }

    fn strip_tag(&mut self, len: &mut usize, tag: &[u8], extra: usize) -> bool {
        if *len > tag.len() + extra && self.reader.peek(tag.len()) == Some(tag) {
            self.reader.skip(tag.len());
            *len -= tag.len();
            return true;
        }
        false
    }

    pub(crate) fn parse_marker(&mut self, marker: Marker) -> Result<(), E> {
        match marker {
            Marker::StartOfFrame(n) => {
                self.s.progressive |= n == 2;
                self.parse_frame()
            }
            Marker::Application(n @ (0 | 1 | 2 | 13 | 14)) => self.parse_app(n),
            Marker::DefineQuantizationTable => self.parse_quantization(),
            Marker::DefineHuffmanTable => self.parse_huffman(),
            Marker::StartOfScan => self.parse_scan(),
            Marker::EndOfImage => Err(E::PrematureEndOfImage),
            Marker::DefineArithmeticConditioning | Marker::DefineNumberOfLines => {
                Err(E::UnsupportedMarker(marker))
            }
            Marker::DefineRestartInterval => {
                ensure(self.reader.read_u16()? == 4, E::RestartIntervalLength)?;
                self.s.restart_interval = usize::from(self.reader.read_u16()?);
                self.s.todo = self.s.restart_interval;
                Ok(())
            }
            _ => self.skip_segment(E::MarkerLength),
        }
    }

    fn parse_app(&mut self, n: u8) -> Result<(), E> {
        let skip = match n {
            0 => {
                let mut l = self.reader.read_u16()?;
                ensure(l >= 2, E::MarkerLength(l))?;
                if l > 5 && self.reader.has(5) {
                    let mut tag = [0_u8; 5];
                    assert!(self.reader.read_exact(&mut tag).is_some());
                    self.s.motion_jpeg |= &tag == b"AVI1\0";
                    l -= 5;
                }
                usize::from(l.saturating_sub(2))
            }
            1 => {
                let mut l = self.seg_len()? - 2;
                if self.strip_tag(&mut l, b"Exif\0\0", 0) {
                    self.s.exif = Some(self.reader.peek(l).expect("checked").to_vec());
                }
                l
            }
            2 => {
                let mut l = self.seg_len()? - 2;
                if self.strip_tag(&mut l, b"ICC_PROFILE\0", 2) {
                    let (seq, cnt) = (self.reader.read_u8_z(), self.reader.read_u8_z());
                    l -= 2;
                    let data = self.reader.peek(l).expect("checked").to_vec();
                    self.s.icc_chunks.push((seq, cnt, data));
                }
                l
            }
            13 => {
                let mut l = usize::from(self.reader.read_u16().unwrap_or(0));
                ensure(l >= 2, E::App13Length)?;
                l -= 2;
                if l > 13 && self.reader.peek(13).ok_or(E::NoMoreBytes)? == b"Photoshop 3.0" {
                    self.reader.skip(13);
                    l -= 13;
                    self.reader.peek(l).ok_or(E::NoMoreBytes)?;
                }
                l
            }
            _ => {
                let l = self.seg_len()?;
                ensure(l >= 14, E::App14Length)?;
                if self.reader.peek(5) == Some(b"Adobe") {
                    self.reader.skip(11);
                    let t = self.reader.read_u8_z();
                    self.input = match t {
                        0 => ColorSpace::Cmyk,
                        1 => ColorSpace::YCbCr,
                        2 => ColorSpace::Ycck,
                        _ => return Err(E::AdobeTransform(t)),
                    };
                    l.saturating_sub(14)
                } else {
                    l.saturating_sub(2)
                }
            }
        };
        self.reader.skip(skip);
        Ok(())
    }

    fn parse_huffman(&mut self) -> Result<(), E> {
        let mut rem = i32::from(
            self.reader
                .read_u16()?
                .checked_sub(2)
                .ok_or(E::HuffmanLength)?,
        );
        while rem > 16 {
            let info = self.reader.read_u8()?;
            let (class, idx) = (info >> 4, usize::from(info & 0x0F));
            ensure(idx < COMPONENTS_MAX, E::HuffmanIndex(idx))?;
            ensure(class <= 1, E::HuffmanClass(class))?;
            let mut counts = [0_u8; 16];
            self.reader
                .read_exact(&mut counts)
                .ok_or(E::ExhaustedData)?;
            rem -= 17;
            let symbols: i32 = counts.iter().map(|&c| i32::from(c)).sum();
            ensure(symbols <= 256, E::HuffmanSymbolCount)?;
            if symbols > rem {
                return Err(E::HuffmanTableLength {
                    symbols,
                    length: rem,
                });
            }
            rem -= symbols;
            let mut values = [0_u8; 256];
            self.reader
                .read_exact(&mut values[..symbols as usize])
                .ok_or(E::ShortSymbols)?;
            let t = Box::new(HuffmanTable::new(&counts, values, class == 0)?);
            (if class == 0 {
                &mut self.s.dc
            } else {
                &mut self.s.ac
            })[idx] = Some(t);
        }
        ensure(rem <= 0, E::HuffmanDefinition)
    }

    fn parse_quantization(&mut self) -> Result<(), E> {
        let mut rem = self
            .reader
            .read_u16()?
            .checked_sub(2)
            .ok_or(E::QuantizationLength)?;
        while rem > 0 {
            let info = self.reader.read_u8()?;
            let (prec, pos) = (usize::from(info >> 4), usize::from(info & 0x0F));
            let needed = 64 * (prec + 1) + 1;
            if needed as u16 > rem {
                return Err(E::QuantizationTableBytes { left: rem, needed });
            }
            ensure(prec <= 1, E::QuantizationPrecision(prec))?;
            let mut table = [0_i32; 64];
            for dst in UNZIGZAG {
                table[dst] = if prec == 0 {
                    i32::from(self.reader.read_u8().map_err(|_| E::ShortSymbols)?)
                } else {
                    i32::from(self.reader.read_u16()?)
                };
            }
            rem -= needed as u16;
            ensure(pos < COMPONENTS_MAX, E::QuantizationPosition(pos))?;
            self.s.quant[pos] = Some(table);
        }
        Ok(())
    }

    fn parse_frame(&mut self) -> Result<(), E> {
        ensure(self.s.components.is_empty(), E::SecondFrame)?;
        let (length, prec) = (self.reader.read_u16()?, self.reader.read_u8()?);
        ensure(prec == 8, E::Precision(prec))?;
        (self.s.height, self.s.width) = (self.reader.read_u16()?, self.reader.read_u16()?);
        ensure(self.s.width != 0 && self.s.height != 0, E::ZeroDimension)?;
        let count = self.reader.read_u8()?;
        ensure(count != 0, E::ZeroComponents)?;
        let expected = 8 + 3 * u16::from(count);
        if length != expected {
            return Err(E::FrameLength { expected, length });
        }
        if count == 1 {
            (self.input, self.output) = (ColorSpace::Luma, ColorSpace::Luma);
        } else if count == 4 && self.input == ColorSpace::YCbCr {
            self.input = ColorSpace::Cmyk;
        }
        let mut comps = Vec::with_capacity(usize::from(count));
        for idx in 0..count {
            let mut b = [0_u8; 3];
            self.reader.read_exact(&mut b).ok_or(E::ShortComponent)?;
            ensure(usize::from(idx) < COMPONENTS_MAX, E::ComponentPosition(idx))?;
            let (h, v, q) = (usize::from(b[1] >> 4), usize::from(b[1] & 0x0F), b[2]);
            ensure(usize::from(q) < COMPONENTS_MAX, E::QuantizationNumber(q))?;
            ensure(h.is_power_of_two(), E::HorizontalSample(h))?;
            ensure(v.is_power_of_two(), E::VerticalSample(v))?;
            comps.push(Component {
                idx,
                id: b[0],
                v_sample: v,
                h_sample: h,
                q_num: q,
                stride: h,
                needed: true,
                row_factor: 1,
                ..Default::default()
            });
        }
        self.s.components = comps;
        Ok(())
    }

    pub(crate) fn parse_scan(&mut self) -> Result<(), E> {
        let (len, count) = (self.reader.read_u16()?, self.reader.read_u8()?);
        self.s.scan.count = count;
        ensure(len == 6 + 2 * u16::from(count), E::ScanLength(len))?;
        ensure((1..=4).contains(&count), E::ScanComponents(count))?;
        ensure(!self.s.components.is_empty(), E::ScanBeforeFrame)?;
        let mut seen = [None; 4];
        for i in 0..usize::from(count) {
            let id = self.reader.read_u8()?;
            ensure(!seen.contains(&Some(id)), E::DuplicateScanComponent(id))?;
            seen[i] = Some(id);
            let tbl = self.reader.read_u8()?;
            let found =
                self.s
                    .components
                    .iter()
                    .position(|c| c.id == id)
                    .ok_or(E::ScanComponentId {
                        id,
                        count: self.s.components.len(),
                    })?;
            let c = &mut self.s.components[found];
            (c.dc_table, c.ac_table) = (usize::from(tbl >> 4), usize::from(tbl & 0x0F));
            self.s.scan.order[i] = found;
        }
        (self.s.scan.start, self.s.scan.end) = (self.reader.read_u8()?, self.reader.read_u8()?);
        let approx = self.reader.read_u8()?;
        self.s.scan.ah = approx >> 4;
        ensure(self.s.scan.end <= 63, E::SpectralEnd(self.s.scan.end))?;
        ensure(self.s.scan.start <= 63, E::SpectralStart(self.s.scan.start))?;
        if self.s.scan.ah > 13 {
            return Err(E::SuccessiveHigh {
                previous_low: self.s.scan.al,
            });
        }
        self.s.scan.al = approx & 0x0F;
        ensure(self.s.scan.al <= 13, E::SuccessiveLow(self.s.scan.al))
    }
}
