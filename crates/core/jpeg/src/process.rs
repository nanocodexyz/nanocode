use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ops::Range;

use crate::color::convert_row;
use crate::decoder::{COMPONENTS_MAX, Component, Decoder};
use crate::error::{ColorSpace, JpegError as E, ensure};
use crate::huffman::HuffmanTable;

pub(crate) const DC_LUMA_COUNTS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
pub(crate) const DC_CHROMA_COUNTS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
pub(crate) const DC_VALUES: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
pub(crate) const AC_LUMA_COUNTS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7D];
pub(crate) const AC_CHROMA_COUNTS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
pub(crate) const AC_LUMA_VALUES: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7,
    0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5,
    0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2,
    0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];
pub(crate) const AC_CHROMA_VALUES: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0,
    0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26,
    0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5,
    0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3,
    0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA,
    0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SampleRatio {
    Hv,
    V,
    H,
    Generic(usize, usize),
    #[default]
    None,
}

impl SampleRatio {
    const fn of(h: usize, v: usize) -> Self {
        match (h, v) {
            (1, 1) => Self::None,
            (1, 2) => Self::V,
            (2, 1) => Self::H,
            (2, 2) => Self::Hv,
            _ => Self::Generic(h, v),
        }
    }

    const fn sample(self) -> usize {
        match self {
            Self::Hv => 4,
            Self::V | Self::H => 2,
            Self::Generic(h, v) => h * v,
            Self::None => 1,
        }
    }

    fn apply(
        self,
        inp: &[i16],
        near: &[i16],
        far: &[i16],
        tmp: &mut [i16],
        out: &mut [i16],
    ) -> Result<(), E> {
        match self {
            Self::None => Ok(()),
            Self::H => upsample_h(inp, out),
            Self::V => upsample_v(inp, near, far, out),
            Self::Hv => {
                ensure(inp.len() * 4 == out.len(), E::LayoutOutOfBounds)?;
                upsample_v(inp, near, far, tmp)?;
                let ((st, sb), (ot, ob)) =
                    (tmp.split_at(tmp.len() / 2), out.split_at_mut(out.len() / 2));
                upsample_h(st, ot)?;
                upsample_h(sb, ob)
            }
            Self::Generic(_, _) => {
                if let Some(f) = out.len().checked_div(inp.len()).filter(|&f| f > 0) {
                    for (&s, chunk) in inp.iter().zip(out.chunks_exact_mut(f)) {
                        chunk.fill(s);
                    }
                }
                Ok(())
            }
        }
    }
}

fn upsample_h(inp: &[i16], out: &mut [i16]) -> Result<(), E> {
    ensure(
        inp.len() * 2 == out.len() && out.len() > 4 && inp.len() > 2,
        E::LayoutOutOfBounds,
    )?;
    (out[0], out[1]) = (inp[0], (inp[0] * 3 + inp[1] + 2) >> 2);
    let done = nanocode_sys::jpeg::upsample_horizontal(inp, out);
    for (pair, w) in out[2 + 2 * done..]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(inp[done..].windows(3))
    {
        let s = 3 * w[1] + 2;
        *pair = [(s + w[0]) >> 2, (s + w[2]) >> 2];
    }
    let (oe, ie) = (out.len() - 2, inp.len() - 2);
    (out[oe], out[oe + 1]) = ((3 * inp[ie] + inp[ie + 1] + 2) >> 2, inp[ie + 1]);
    Ok(())
}

fn upsample_v(inp: &[i16], near: &[i16], far: &[i16], out: &mut [i16]) -> Result<(), E> {
    ensure(
        inp.len() * 2 == out.len() && near.len() == inp.len() && far.len() == inp.len(),
        E::LayoutOutOfBounds,
    )?;
    let done = nanocode_sys::jpeg::upsample_vertical(inp, near, far, out);
    let (top, bot) = out.split_at_mut(inp.len());
    for (nbrs, dst_row) in [(near, top), (far, bot)] {
        for ((s, n), dst) in inp[done..]
            .iter()
            .zip(&nbrs[done..])
            .zip(&mut dst_row[done..])
        {
            *dst = (3 * s + 2 + n) >> 2;
        }
    }
    Ok(())
}

pub(crate) fn zeroed<T: Clone + Default>(factors: &[usize]) -> Result<Vec<T>, E> {
    let len = factors
        .iter()
        .try_fold(1_usize, |a, &f| a.checked_mul(f))
        .ok_or(E::Allocation)?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| E::Allocation)?;
    buf.resize(len, T::default());
    Ok(buf)
}

fn sl(s: &[i16], r: Range<usize>) -> Result<&[i16], E> {
    s.get(r).ok_or(E::LayoutOutOfBounds)
}
fn sl_m(s: &mut [i16], r: Range<usize>) -> Result<&mut [i16], E> {
    s.get_mut(r).ok_or(E::LayoutOutOfBounds)
}
fn planes<'a>(cs: &'a [Component], f: fn(&Component) -> &[i16]) -> [&'a [i16]; 4] {
    core::array::from_fn(|i| cs.get(i).map_or(&[][..], f))
}

pub(crate) struct OutputState<'p> {
    pixels: &'p mut [u8],
    written: usize,
    mcu_height: usize,
    width: usize,
    padded: usize,
    scratch: Vec<i16>,
}

impl<'p> OutputState<'p> {
    pub(crate) fn new(d: &Decoder<'_>, pixels: &'p mut [u8], mcu_height: usize) -> Result<Self, E> {
        let width = usize::from(d.s.width);
        let unit = match d.s.ratio {
            SampleRatio::None | SampleRatio::V => 8,
            SampleRatio::H | SampleRatio::Hv => 16,
            SampleRatio::Generic(h, _) => h * 8,
        };
        let scratch = zeroed(&[usize::from(d.s.interleaved), d.s.components[0].stride])?;
        Ok(Self {
            pixels,
            written: 0,
            mcu_height,
            width,
            padded: width.div_ceil(unit) * unit,
            scratch,
        })
    }
}

impl Decoder<'_> {
    pub(crate) fn prepare_decode(&mut self, check_tables: bool) -> Result<(usize, usize), E> {
        if self.s.components.len() == 3 && self.input == ColorSpace::Cmyk {
            self.input = ColorSpace::Rgb;
        }
        let (w, h) = (usize::from(self.s.width), usize::from(self.s.height));
        for c in &mut self.s.components {
            (self.s.h_max, self.s.v_max) =
                (self.s.h_max.max(c.h_sample), self.s.v_max.max(c.v_sample));
            (self.s.mcu_cols, self.s.mcu_rows) =
                (w.div_ceil(self.s.h_max * 8), h.div_ceil(self.s.v_max * 8));
            self.s.interleaved |= self.s.h_max != 1 || self.s.v_max != 1;
            if self.s.quant[usize::from(c.q_num)].is_none() {
                return Err(E::MissingQuantizationTable(c.position()));
            }
            c.stride *= self.s.mcu_cols * 8;
        }
        if self
            .s
            .components
            .iter()
            .any(|c| c.idx == 0 && (c.h_sample == 2 || c.v_sample == 2))
        {
            for c in &mut self.s.components {
                if c.idx != 0 && (c.h_sample != 1 || c.v_sample != 1) {
                    c.row_factor = 2;
                }
            }
        }
        if self.s.motion_jpeg {
            let defaults: [(bool, usize, &[u8; 16], &[u8]); 4] = [
                (true, 0, &DC_LUMA_COUNTS, &DC_VALUES),
                (true, 1, &DC_CHROMA_COUNTS, &DC_VALUES),
                (false, 0, &AC_LUMA_COUNTS, &AC_LUMA_VALUES),
                (false, 1, &AC_CHROMA_COUNTS, &AC_CHROMA_VALUES),
            ];
            for (is_dc, slot, counts, vals) in defaults {
                let dst = if is_dc {
                    &mut self.s.dc[slot]
                } else {
                    &mut self.s.ac[slot]
                };
                if dst.is_none() {
                    *dst = Some(Box::new(HuffmanTable::from_symbols(counts, vals, is_dc)?));
                }
            }
        }
        if self.input.components() > self.s.components.len() {
            if self.input != ColorSpace::Ycck {
                return Err(E::ComponentCount {
                    expected: self.input.components(),
                    found: self.s.components.len(),
                });
            }
            self.input = ColorSpace::YCbCr;
        }
        if check_tables {
            self.check_tables()?;
        }
        if self.input == ColorSpace::Luma && self.s.interleaved {
            (self.s.h_max, self.s.v_max, self.s.interleaved, self.s.ratio) =
                (1, 1, false, SampleRatio::None);
            self.output = ColorSpace::Luma;
            let f = &mut self.s.components[0];
            (f.h_sample, f.v_sample, f.stride) = (1, 1, w.div_ceil(8) * 8);
        }
        if self.s.interleaved && (self.s.h_max != 1 || self.s.v_max != 1) {
            self.s.ratio = SampleRatio::of(self.s.h_max, self.s.v_max);
            for c in &mut self.s.components {
                c.ratio = SampleRatio::of(self.s.h_max / c.h_sample, self.s.v_max / c.v_sample);
                let (row, sample) = (c.stride * c.v_sample, c.ratio.sample());
                (c.row, c.row_up, c.first_row) =
                    (zeroed(&[row])?, zeroed(&[row])?, zeroed(&[row, sample])?);
                c.first_row.fill(128);
                c.upsampled = zeroed(&[c.stride, sample, c.row_factor, 8])?;
            }
        }
        let (mcu_w, mut mcu_h) = if self.s.interleaved {
            (self.s.mcu_cols, self.s.mcu_rows)
        } else {
            (w.div_ceil(8), h.div_ceil(8))
        };
        if self.s.interleaved
            && self.input.components() > 1
            && self.output.components() == 1
            && matches!(self.s.ratio, SampleRatio::V | SampleRatio::Hv)
        {
            mcu_h = mcu_h * self.s.v_max / self.s.h_max;
            self.s.row_factor = 2;
        }
        Ok((mcu_w, mcu_h))
    }

    pub(crate) fn prepare_samples(&mut self, alloc: bool, four_ch: bool) -> Result<(), E> {
        let last = self.output.components() - 1;
        for (i, c) in self.s.components.iter_mut().enumerate() {
            c.needed = last.min(i) == i || four_ch;
            if alloc && c.needed {
                c.samples = zeroed(&[c.stride, c.v_sample, 8])?;
            }
        }
        Ok(())
    }

    pub(crate) fn finish_buffered(
        &mut self,
        buffers: &[Vec<i16>; COMPONENTS_MAX],
        mcu_h: usize,
        alloc: bool,
        pixels: &mut [u8],
        mut fill_row: impl FnMut(usize, &mut Component, &[i16], usize) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut out = OutputState::new(self, pixels, mcu_h)?;
        self.prepare_samples(
            alloc,
            matches!(self.input, ColorSpace::Ycck | ColorSpace::Cmyk),
        )?;
        for row in 0..mcu_h {
            for (i, (c, buf)) in self.s.components.iter_mut().zip(buffers).enumerate() {
                if c.needed {
                    let step = buf.len() / mcu_h;
                    fill_row(i, c, &buf[row * step..(row + 1) * step], row * step)?;
                }
            }
            self.post_process(&mut out, row)?;
        }
        Ok(())
    }

    pub(crate) fn post_process(&mut self, out: &mut OutputState<'_>, row: usize) -> Result<(), E> {
        let out_c = self.output.components();
        let n_c = if out_c < self.s.components.len() && self.output == ColorSpace::Luma {
            out_c
        } else {
            self.s.components.len()
        };
        let row_bytes = out.width * out_c;
        let write_rows = |out: &mut OutputState<'_>, count: usize, s: [&[i16]; 4]| {
            for (i, dst_row) in out.pixels[out.written..]
                .chunks_exact_mut(row_bytes)
                .take(count)
                .enumerate()
            {
                let mut rows: [&[i16]; 4] = [&[]; 4];
                for (dst, plane) in rows.iter_mut().zip(s).take(n_c) {
                    *dst = sl(plane, i * out.padded..(i + 1) * out.padded)?;
                }
                convert_row(
                    &rows,
                    self.input,
                    self.output,
                    dst_row,
                    out.width,
                    out.padded,
                )?;
                out.written += row_bytes;
            }
            Ok(())
        };
        if !self.s.interleaved || self.output == ColorSpace::Luma {
            let mult = if let SampleRatio::Generic(_, v) = self.s.ratio {
                8 * v
            } else {
                8
            };
            return write_rows(
                out,
                mult * self.s.row_factor,
                planes(&self.s.components, |c| &c.samples),
            );
        }
        let vert = self
            .s
            .components
            .iter()
            .any(|c| matches!(c.ratio, SampleRatio::Hv | SampleRatio::V));
        for c in &mut self.s.components {
            upsample_component(c, out.mcu_height, row, &mut out.scratch, vert)?;
        }
        if vert {
            if row > 0 {
                write_rows(
                    out,
                    self.s.row_factor * self.s.v_max,
                    planes(&self.s.components, |c| &c.first_row),
                )?;
            }
            for c in &mut self.s.components {
                if c.ratio != SampleRatio::H {
                    let size = c.v_sample * c.stride * c.ratio.sample();
                    let last = c
                        .samples
                        .rchunks_exact(size)
                        .next()
                        .filter(|l| l.len() == c.first_row.len())
                        .ok_or(E::LayoutOutOfBounds)?;
                    c.first_row.copy_from_slice(last);
                }
            }
        }
        let s = planes(&self.s.components, |c| {
            if c.ratio == SampleRatio::None {
                &c.samples
            } else {
                &c.upsampled
            }
        });
        let skip = usize::from(vert && row != out.mcu_height.saturating_sub(1));
        write_rows(out, (8 - skip) * self.s.row_factor * self.s.v_max, s)
    }
}

fn upsample_component(
    c: &mut Component,
    mcu_h: usize,
    row: usize,
    tmp: &mut [i16],
    vert: bool,
) -> Result<(), E> {
    let (ratio, w) = (c.ratio, c.stride);
    if ratio == SampleRatio::None {
        return Ok(());
    }
    if matches!(ratio, SampleRatio::V | SampleRatio::Hv) {
        let written = w * ratio.sample();
        if row > 0 {
            ratio.apply(
                &c.row,
                &c.row_up,
                sl(&c.samples, 0..w)?,
                tmp,
                sl_m(&mut c.first_row, 0..written)?,
            )?;
        }
        let (stride, last, is_last) = (
            w * c.v_sample,
            c.samples.len() / w - 1,
            row == mcu_h.saturating_sub(1),
        );
        let row_s = |i: usize| sl(&c.samples, i * stride..(i + 1) * stride);
        for (pos, cur) in c.samples.chunks_exact(w).enumerate() {
            if pos == last && !is_last {
                let prev = row_s(pos - 1)?;
                ensure(
                    c.row_up.len() == prev.len() && c.row.len() == cur.len(),
                    E::LayoutOutOfBounds,
                )?;
                c.row_up.copy_from_slice(prev);
                c.row.copy_from_slice(cur);
                break;
            }
            let up = if pos == 0 {
                if row == 0 { row_s(0)? } else { &c.row }
            } else {
                row_s(pos - 1)?
            };
            let dst = sl_m(&mut c.upsampled, pos * written..(pos + 1) * written)?;
            ratio.apply(cur, up, row_s((pos + 1).min(last))?, tmp, dst)?;
        }
        return Ok(());
    }
    if ratio == SampleRatio::H {
        ensure(
            c.samples.len() * 2 == c.upsampled.len(),
            E::LayoutOutOfBounds,
        )?;
        if vert {
            let last = c
                .upsampled
                .rchunks_exact(c.first_row.len())
                .next()
                .ok_or(E::LayoutOutOfBounds)?;
            c.first_row.copy_from_slice(last);
        }
    }
    for (inp, out) in c
        .samples
        .chunks_exact(w)
        .zip(c.upsampled.chunks_exact_mut(w * ratio.sample()))
    {
        ratio.apply(inp, &[], &[], &mut [], out)?;
    }
    Ok(())
}
