use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::bitstream::BitStream;
use crate::decoder::{ByteReader, COMPONENTS_MAX, Decoder};
use crate::error::{JpegError as E, TableClass, ensure};
use crate::huffman::HuffmanTable;
use crate::idct;
use crate::marker::Marker;
use crate::process::{OutputState, zeroed};

fn next_marker(r: &mut ByteReader<'_>, s: &mut BitStream) -> Result<Marker, E> {
    if let Some(m) = s.marker.take() {
        return Ok(m);
    }
    while !r.eof() {
        if r.read_u8()? != 0xFF {
            continue;
        }
        let mut next = r.read_u8()?;
        while next == 0xFF {
            next = r.read_u8()?;
        }
        if next != 0 {
            return Marker::from_byte(next).ok_or(E::UnknownMarker(next));
        }
    }
    Err(E::ExhaustedData)
}

fn huffman_at(
    t: &[Option<Box<HuffmanTable>>; COMPONENTS_MAX],
    slot: usize,
) -> Result<&HuffmanTable, E> {
    t.get(slot)
        .ok_or(E::HuffmanSlot(slot))?
        .as_deref()
        .ok_or(E::HuffmanTableMissing(slot))
}

impl Decoder<'_> {
    pub(crate) fn decode_into(&mut self, pixels: &mut [u8]) -> Result<(), E> {
        if self.s.progressive {
            self.decode_progressive(pixels)
        } else {
            self.decode_sequential(pixels)
        }
    }

    pub(crate) fn check_tables(&self) -> Result<(), E> {
        for c in &self.s.components {
            for (class, slot) in [
                (TableClass::Dc, self.s.dc.get(c.dc_table)),
                (TableClass::Ac, self.s.ac.get(c.ac_table)),
            ] {
                match slot {
                    None => {
                        return Err(E::MissingHuffmanSlot {
                            class,
                            component: c.position(),
                        });
                    }
                    Some(None) => {
                        return Err(E::MissingHuffmanTable {
                            class,
                            component: c.position(),
                        });
                    }
                    Some(Some(_)) => {}
                }
            }
        }
        Ok(())
    }

    fn decode_sequential(&mut self, pixels: &mut [u8]) -> Result<(), E> {
        let (mcu_w, mcu_h) = self.prepare_decode(true)?;
        let n = self.s.components.len();
        self.prepare_samples(true, n == 4)?;
        let single = usize::from(self.s.scan.count) == n;
        let mut buffers: [Vec<i16>; COMPONENTS_MAX] = Default::default();
        if !single {
            for (c, buf) in self.s.components.iter().zip(&mut buffers) {
                *buf = zeroed(&[mcu_w, c.v_sample, c.h_sample, mcu_h, 64])?;
            }
        }
        let (mut stream, mut blk) = (BitStream::default(), [0_i32; 64]);
        let mut out = OutputState::new(self, pixels, mcu_h)?;
        'scans: loop {
            for row in 0..mcu_h {
                if stream.overread > 37 {
                    break;
                }
                let order = self.s.scan.order;
                for col in 0..mcu_w {
                    for &idx in &order[..usize::from(self.s.scan.count)] {
                        let c = &mut self.s.components[idx];
                        let dc = self.s.dc[c.dc_table & 3]
                            .as_deref()
                            .ok_or(E::LayoutOutOfBounds)?;
                        let ac = self.s.ac[c.ac_table & 3]
                            .as_deref()
                            .ok_or(E::LayoutOutOfBounds)?;
                        let q = self.s.quant[usize::from(c.q_num)]
                            .as_ref()
                            .ok_or(E::LayoutOutOfBounds)?;
                        let stride = c.stride;
                        for v in 0..c.v_sample {
                            for h in 0..c.h_sample {
                                blk.fill(0);
                                let kind = stream.decode_block(
                                    &mut self.reader,
                                    (dc, ac, q),
                                    &mut blk,
                                    &mut c.dc_pred,
                                )?;
                                if c.needed {
                                    let ch: &mut [i16] = if single {
                                        &mut c.samples
                                    } else {
                                        buffers[idx]
                                            .get_mut(row * stride * 8 * c.v_sample..)
                                            .ok_or(E::LayoutOutOfBounds)?
                                    };
                                    idct::transform(
                                        &mut blk,
                                        ch,
                                        stride * v * 8 + (col * c.h_sample + h) * 8,
                                        stride,
                                        kind,
                                    )?;
                                }
                            }
                        }
                    }
                    if self.tick_restart(&mut stream)? {
                        continue;
                    }
                    if stream.marker.is_some() && stream.bits_left == 0 {
                        break;
                    }
                }
                if single {
                    self.post_process(&mut out, row)?;
                }
                if let Some(m) = stream.marker {
                    match m {
                        Marker::EndOfImage => (stream.marker, stream.seen_eoi) = (None, true),
                        Marker::Restart(_) if self.s.todo == 0 => {
                            self.handle_restart(&mut stream)?
                        }
                        Marker::Restart(_) => {}
                        _ => {
                            self.parse_marker(m)?;
                            stream.reset();
                            if m == Marker::StartOfScan && !single {
                                continue 'scans;
                            }
                            return Ok(());
                        }
                    }
                }
            }
            break;
        }
        if !single {
            self.finish_buffered(&buffers, self.s.mcu_rows, false, pixels, |_, c, src, _| {
                c.samples
                    .get_mut(..src.len())
                    .ok_or(E::LayoutOutOfBounds)?
                    .copy_from_slice(src);
                Ok(())
            })?;
        }
        Ok(())
    }

    fn decode_progressive(&mut self, pixels: &mut [u8]) -> Result<(), E> {
        let (mcu_w, mcu_h) = self.prepare_decode(false)?;
        let (mut buffers, mut masks): ([Vec<i16>; COMPONENTS_MAX], [Vec<u64>; COMPONENTS_MAX]) =
            Default::default();
        for ((c, buf), mask) in self
            .s
            .components
            .iter()
            .zip(&mut buffers)
            .zip(&mut masks)
            .take(self.input.components())
        {
            *buf = zeroed(&[mcu_w * 64, c.v_sample, c.h_sample, mcu_h])?;
            *mask = zeroed(&[buf.len() / 64])?;
        }
        let mut stream = BitStream::default();
        (stream.al, stream.ss, stream.se) = (self.s.scan.al, self.s.scan.start, self.s.scan.end);
        self.decode_scan(&mut stream, &mut buffers, &mut masks)?;
        let mut marker = stream.marker.take().ok_or(E::MarkerMissing)?;
        let mut seen = 1;
        while marker != Marker::EndOfImage {
            match marker {
                Marker::StartOfScan => {
                    self.parse_scan()?;
                    (stream.al, stream.ss, stream.se) =
                        (self.s.scan.al, self.s.scan.start, self.s.scan.end);
                    self.decode_scan(&mut stream, &mut buffers, &mut masks)?;
                    let Ok(next) = next_marker(&mut self.reader, &mut stream) else {
                        break;
                    };
                    marker = next;
                    seen += 1;
                    ensure(seen <= 100, E::TooManyScans(100))?;
                    stream.reset();
                    continue;
                }
                Marker::Restart(_) => self.handle_restart(&mut stream)?,
                _ => self.parse_marker(marker)?,
            }
            match next_marker(&mut self.reader, &mut stream) {
                Ok(next) => marker = next,
                Err(_) if matches!(marker, Marker::Restart(_)) && self.reader.eof() => {
                    return Err(E::RestartAtEnd);
                }
                Err(_) => {}
            }
        }
        let mcu_h = if self.s.interleaved {
            self.s.mcu_rows
        } else {
            usize::from(self.s.height.wrapping_add(7) / 8)
        };
        let quant = self.s.quant;
        let mut coeffs = [0_i32; 64];
        self.finish_buffered(&buffers, mcu_h, true, pixels, |idx, c, src, off| {
            let (stride, mut idct_pos) = (c.stride, 0);
            let qtbl = quant[usize::from(c.q_num)].as_ref().expect("checked");
            for v in 0..c.v_sample {
                for col in 0..stride / 8 {
                    let start = col * 64 + v * 8 * stride;
                    let q = src.get(start..start + 64).ok_or(E::InvalidSlice)?;
                    let nz = masks[idx].get((off + start) / 64).ok_or(E::InvalidSlice)?;
                    let ac = if nz >> 1 == 0 {
                        idct::AcCoefficients::Zero
                    } else {
                        idct::AcCoefficients::Unknown
                    };
                    for ((dst, &val), &f) in coeffs.iter_mut().zip(q).zip(qtbl) {
                        *dst = i32::from(val).wrapping_mul(f);
                    }
                    idct::transform(&mut coeffs, &mut c.samples, idct_pos, stride, ac)?;
                    idct_pos += 8;
                }
                idct_pos += 7 * stride;
            }
            Ok(())
        })
    }

    fn decode_scan(
        &mut self,
        stream: &mut BitStream,
        buffers: &mut [Vec<i16>; COMPONENTS_MAX],
        masks: &mut [Vec<u64>; COMPONENTS_MAX],
    ) -> Result<(), E> {
        stream.reset();
        for c in &mut self.s.components {
            c.dc_pred = 0;
        }
        self.s.todo = if self.s.restart_interval != 0 {
            self.s.restart_interval
        } else {
            usize::MAX
        };
        if usize::from(self.s.scan.count) > self.input.components() {
            return Err(E::ScanCount {
                scans: self.s.scan.count,
                components: self.input.components(),
            });
        }
        if self.s.scan.count == 1 {
            ensure(
                self.s.scan.end == 0 || self.s.scan.start != 0,
                E::MergedScan,
            )?;
            let idx = self.s.scan.order[0];
            let c = self
                .s
                .components
                .get(idx)
                .ok_or(E::ScanComponentMissing(idx))?;
            let sampled_y = c.idx == 0 && (c.v_sample != 1 || c.h_sample != 1);
            let (mcu_w, mcu_h) = if sampled_y || !self.s.interleaved {
                (
                    usize::from(self.s.width.wrapping_add(7) / 8),
                    usize::from(self.s.height.wrapping_add(7) / 8),
                )
            } else {
                (self.s.mcu_cols, self.s.mcu_rows)
            };
            let bpr = c.stride / 8;
            for row in 0..mcu_h {
                for col in 0..mcu_w {
                    if self.s.scan.start != 0 && self.s.scan.ah == 0 && stream.eob_run > 0 {
                        stream.eob_run -= 1;
                    } else {
                        let start = 64 * (col + row * bpr);
                        let data: &mut [i16; 64] = buffers[idx]
                            .get_mut(start..start + 64)
                            .ok_or(E::LayoutOutOfBounds)?
                            .try_into()
                            .expect("64");
                        let c = &mut self.s.components[idx];
                        if self.s.scan.start == 0 {
                            let t = self.s.dc[c.dc_table & 3]
                                .as_deref()
                                .ok_or(E::ProgressiveDcTable)?;
                            stream.decode_dc_prog(
                                &mut self.reader,
                                t,
                                &mut data[0],
                                &mut c.dc_pred,
                                self.s.scan.ah,
                            )?;
                        } else {
                            let t = huffman_at(&self.s.ac, c.ac_table)?;
                            let mask =
                                masks[idx].get_mut(start / 64).ok_or(E::LayoutOutOfBounds)?;
                            if self.s.scan.ah == 0 {
                                stream.decode_ac_first(&mut self.reader, t, data, mask)?;
                            } else {
                                stream.decode_ac_refine(&mut self.reader, t, data, mask)?;
                            }
                        }
                    }
                    self.tick_restart(stream)?;
                }
            }
            return Ok(());
        }
        ensure(self.s.scan.end == 0, E::MergedInterleavedScan)?;
        let (count, order) = (usize::from(self.s.scan.count), self.s.scan.order);
        for &idx in &order[..count] {
            let c = self
                .s
                .components
                .get(idx)
                .ok_or(E::ScanComponentMissing(idx))?;
            huffman_at(&self.s.dc, c.dc_table)?;
        }
        for row in 0..self.s.mcu_rows {
            for col in 0..self.s.mcu_cols {
                for &idx in &order[..count] {
                    let c = &mut self.s.components[idx];
                    let t = self.s.dc[c.dc_table].as_deref().expect("checked");
                    for v in 0..c.v_sample {
                        for h in 0..c.h_sample {
                            let pos =
                                64 * (col * c.h_sample + h + (row * c.v_sample + v) * c.stride / 8);
                            let data = buffers[idx].get_mut(pos).ok_or(E::InvalidImage)?;
                            stream.decode_dc_prog(
                                &mut self.reader,
                                t,
                                data,
                                &mut c.dc_pred,
                                self.s.scan.ah,
                            )?;
                        }
                    }
                }
                self.tick_restart(stream)?;
            }
        }
        Ok(())
    }

    fn tick_restart(&mut self, stream: &mut BitStream) -> Result<bool, E> {
        self.s.todo = self.s.todo.wrapping_sub(1);
        if self.s.todo != 0 {
            return Ok(false);
        }
        stream.refill(&mut self.reader);
        if self.s.restart_interval != 0 && stream.marker.is_none() && !stream.seen_eoi {
            stream.marker = Some(next_marker(&mut self.reader, stream)?);
        }
        self.handle_restart(stream)?;
        Ok(true)
    }

    fn handle_restart(&mut self, stream: &mut BitStream) -> Result<(), E> {
        self.s.todo = self.s.restart_interval;
        match stream.marker {
            Some(Marker::Restart(_)) => {
                stream.reset();
                for c in &mut self.s.components {
                    c.dc_pred = 0;
                }
                Ok(())
            }
            Some(Marker::EndOfImage) | None => Ok(()),
            Some(marker) => Err(E::RestartMarker(marker)),
        }
    }
}
