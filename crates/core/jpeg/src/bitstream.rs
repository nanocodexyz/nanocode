use crate::decoder::ByteReader;
use crate::error::JpegError;
use crate::huffman::{HuffmanTable, LOOKAHEAD_BITS};
use crate::idct::AcCoefficients;
use crate::marker::Marker;

pub(crate) const UNZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

#[derive(Default)]
pub(crate) struct BitStream {
    buf: u64,
    aligned: u64,
    pub(crate) bits_left: u8,
    pub(crate) marker: Option<Marker>,
    pub(crate) al: u8,
    pub(crate) ss: u8,
    pub(crate) se: u8,
    pub(crate) eob_run: i32,
    pub(crate) overread: usize,
    pub(crate) seen_eoi: bool,
}

impl BitStream {
    pub(crate) const fn reset(&mut self) {
        (
            self.buf,
            self.aligned,
            self.bits_left,
            self.marker,
            self.eob_run,
        ) = (0, 0, 0, None, 0);
    }

    const fn align(&mut self) {
        self.aligned = self.buf << (64 - self.bits_left);
    }

    const fn drop_bits(&mut self, n: u8) {
        self.bits_left = self.bits_left.saturating_sub(n);
        self.aligned <<= n;
    }

    const fn get_bits(&mut self, n: u8) -> i32 {
        self.aligned = self.aligned.rotate_left(n as u32);
        self.bits_left = self.bits_left.wrapping_sub(n);
        (self.aligned & 1_u64.wrapping_shl(n as u32).wrapping_sub(1)) as i32
    }

    const fn get_bit(&mut self) -> u8 {
        let bit = (self.aligned >> 63) as u8;
        self.drop_bits(1);
        bit
    }

    fn ensure_bits(&mut self, r: &mut ByteReader<'_>, n: u32) {
        for _ in 0..n.min(2) {
            if self.bits_left < 1 {
                self.refill(r);
            }
        }
    }

    #[inline(always)]
    pub(crate) fn refill(&mut self, r: &mut ByteReader<'_>) {
        if self.bits_left >= 32 {
            return;
        }
        if self.marker.is_some() || self.overread > 0 || self.seen_eoi {
            (self.buf, self.bits_left) = (self.buf << 32, self.bits_left + 32);
            return self.align();
        }
        if let Some(word) = r.read_u32() {
            let v = word ^ 0xFFFF_FFFF;
            if !((((v & 0x7F7F_7F7F).wrapping_add(0x7F7F_7F7F)) | v) | 0x7F7F_7F7F) == 0 {
                (self.buf, self.bits_left) =
                    ((self.buf << 32) | u64::from(word), self.bits_left + 32);
                return self.align();
            }
            r.rewind(4);
        }
        for _ in 0..4 {
            let b = r.read_u8_z();
            self.overread += usize::from(r.eof());
            (self.buf, self.bits_left) = ((self.buf << 8) | u64::from(b), self.bits_left + 8);
            if b != 0xFF {
                continue;
            }
            let mut next = r.read_u8_z();
            while next == 0xFF {
                next = r.read_u8_z();
            }
            if next == 0 {
                continue;
            }
            (self.buf, self.bits_left) = (self.buf >> 8, self.bits_left - 8);
            if self.bits_left != 0 {
                self.align();
            }
            self.marker = Marker::from_byte(next);
            if next == 0xD9 {
                (self.buf, self.bits_left) = (self.buf << 8, self.bits_left + 8);
                self.align();
            }
            return;
        }
        self.align();
    }

    #[inline(always)]
    fn decode_sym(&mut self, t: &HuffmanTable, entry: i32) -> Result<i32, JpegError> {
        let (mut len, mut sym) = (entry >> LOOKAHEAD_BITS, entry & 511);
        if len > i32::from(LOOKAHEAD_BITS) {
            sym = (self.aligned >> 48) as i32;
            while len < 17 && sym >= t.maximum_code[len as usize] {
                len += 1;
            }
            if len == 17 {
                return Err(JpegError::HuffmanCode(sym));
            }
            let i = ((sym >> (16 - len)).wrapping_add(t.offset[len as usize]) & 0xFF) as usize;
            sym = i32::from(t.values[i]);
        }
        self.drop_bits(len as u8);
        Ok(sym)
    }

    #[inline(always)]
    fn decode_dc(
        &mut self,
        r: &mut ByteReader<'_>,
        t: &HuffmanTable,
        pred: &mut i32,
    ) -> Result<(), JpegError> {
        self.refill(r);
        let mut sym = self.decode_sym(
            t,
            t.lookup[(self.aligned >> (64 - LOOKAHEAD_BITS)) as usize],
        )?;
        if sym != 0 {
            let bits = self.get_bits(sym as u8);
            sym = extend(bits, sym);
        }
        *pred = pred.wrapping_add(sym);
        Ok(())
    }

    #[inline(always)]
    fn decode_ac_loop(
        &mut self,
        r: &mut ByteReader<'_>,
        t: &HuffmanTable,
        (start, end, prog): (usize, usize, bool),
        mut on_coeff: impl FnMut(usize, i32),
    ) -> Result<usize, JpegError> {
        let mut pos = start;
        loop {
            self.refill(r);
            let peek = (self.aligned >> (64 - LOOKAHEAD_BITS)) as usize;
            let fast = t.fast_ac[peek];
            if fast != 0 {
                pos += ((fast >> 4) & 15) as usize;
                on_coeff(pos.min(63), i32::from(fast >> 8));
                self.drop_bits((fast & 15) as u8);
                pos += 1;
            } else {
                let sym = self.decode_sym(t, t.lookup[peek])?;
                let (run, size) = (sym >> 4, sym & 15);
                if size != 0 {
                    pos += run as usize;
                    let bits = self.get_bits(size as u8);
                    on_coeff(pos & 63, extend(bits, size));
                    pos += 1;
                } else if run == 15 {
                    pos += 16;
                } else {
                    if prog {
                        self.eob_run = (1 << run) + self.get_bits(run as u8) - 1;
                    }
                    return Ok(end + 1);
                }
            }
            if pos > end {
                return Ok(pos);
            }
        }
    }

    pub(crate) fn decode_block(
        &mut self,
        r: &mut ByteReader<'_>,
        (dc, ac, q): (&HuffmanTable, &HuffmanTable, &[i32; 64]),
        blk: &mut [i32; 64],
        pred: &mut i32,
    ) -> Result<AcCoefficients, JpegError> {
        self.decode_dc(r, dc, pred)?;
        blk[0] = pred.wrapping_mul(q[0]);
        let mut written = 0_i32;
        let pos = self.decode_ac_loop(r, ac, (1, 63, false), |zz, val| {
            let dst = UNZIGZAG[zz];
            let v = val.wrapping_mul(q[dst]);
            blk[dst] = v;
            written |= v;
        })?;
        Ok(if pos > 64 {
            AcCoefficients::Unknown
        } else {
            AcCoefficients::from_written(written)
        })
    }

    pub(crate) fn decode_dc_prog(
        &mut self,
        r: &mut ByteReader<'_>,
        t: &HuffmanTable,
        coeff: &mut i16,
        pred: &mut i32,
        ah: u8,
    ) -> Result<(), JpegError> {
        if ah == 0 {
            self.decode_dc(r, t, pred)?;
            *coeff = (*pred as i16).wrapping_mul(1_i16 << self.al);
        } else {
            self.ensure_bits(r, 1);
            if self.get_bit() == 1 {
                *coeff = coeff.wrapping_add(1 << self.al);
            }
        }
        Ok(())
    }

    pub(crate) fn decode_ac_first(
        &mut self,
        r: &mut ByteReader<'_>,
        t: &HuffmanTable,
        blk: &mut [i16; 64],
        mask: &mut u64,
    ) -> Result<(), JpegError> {
        let shift = self.al;
        self.decode_ac_loop(
            r,
            t,
            (usize::from(self.ss), usize::from(self.se), true),
            |zz, val| {
                let c = (val as i16).wrapping_mul(1 << shift);
                blk[UNZIGZAG[zz]] = c;
                *mask = (*mask & !(1_u64 << zz)) | (u64::from(c != 0) << zz);
            },
        )?;
        Ok(())
    }

    pub(crate) fn decode_ac_refine(
        &mut self,
        r: &mut ByteReader<'_>,
        t: &HuffmanTable,
        blk: &mut [i16; 64],
        mask: &mut u64,
    ) -> Result<(), JpegError> {
        let bit = (1_i32 << self.al) as i16;
        let (mut pos, end, mut nz) = (self.ss, self.se, *mask);
        while self.eob_run == 0 {
            self.refill(r);
            let sym = self.decode_sym(
                t,
                t.lookup[(self.aligned >> (64 - LOOKAHEAD_BITS)) as usize],
            )?;
            let (run, size) = (sym >> 4, sym & 15);
            let val = match size {
                0 if run != 15 => {
                    self.eob_run = (1 << run) + self.get_bits(run as u8);
                    break;
                }
                0 => 0,
                1 => {
                    if self.get_bit() == 1 {
                        bit
                    } else {
                        -bit
                    }
                }
                _ => return Err(JpegError::RefineCode),
            };
            if pos <= end {
                let band = band_mask(pos, end);
                let mut zeros = !nz & band;
                for _ in 0..run {
                    zeros &= zeros.wrapping_sub(1);
                }
                let (stop, corr) = if zeros != 0 {
                    let z = zeros.trailing_zeros() as u8;
                    (z, nz & band & ((1_u64 << z) - 1))
                } else {
                    (end, nz & band)
                };
                self.correct_bits(r, blk, corr, bit, None);
                pos = stop;
            }
            if val != 0 {
                blk[UNZIGZAG[usize::from(pos) & 63]] = val;
                nz |= 1_u64 << (pos & 63);
                *mask = nz;
            }
            pos += 1;
            if pos > end {
                break;
            }
        }
        if self.eob_run > 0 {
            if nz >> 1 != 0 {
                self.refill(r);
                if pos <= end {
                    self.correct_bits(r, blk, nz & band_mask(pos, end), bit, Some((pos, end)));
                }
            }
            self.eob_run -= 1;
        }
        Ok(())
    }

    fn correct_bits(
        &mut self,
        r: &mut ByteReader<'_>,
        blk: &mut [i16; 64],
        mut bits: u64,
        bit: i16,
        band: Option<(u8, u8)>,
    ) {
        let mut cur = band.map_or(0, |(s, _)| u32::from(s));
        while bits != 0 {
            let idx = bits.trailing_zeros();
            bits &= bits - 1;
            if band.is_some() {
                self.ensure_bits(r, idx - cur);
                cur = idx + 1;
            }
            let c = &mut blk[UNZIGZAG[idx as usize]];
            if self.get_bit() == 1 && (*c & bit) == 0 {
                *c = if *c >= 0 {
                    c.wrapping_add(bit)
                } else {
                    c.wrapping_sub(bit)
                };
            }
            self.ensure_bits(r, 1);
        }
        if let Some((_, end)) = band {
            self.ensure_bits(r, u32::from(end) + 1 - cur);
        }
    }
}

const fn band_mask(s: u8, e: u8) -> u64 {
    (u64::MAX >> (63 - e)) & (u64::MAX << s)
}

const fn extend(bits: i32, size: i32) -> i32 {
    let sign = bits.wrapping_sub(1_i32.wrapping_shl(size.wrapping_sub(1) as u32)) >> 31;
    bits.wrapping_add(sign & (-1_i32).wrapping_shl(size as u32).wrapping_add(1))
}
