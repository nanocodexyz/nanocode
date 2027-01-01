use alloc::vec::Vec;

use crate::Color;
use crate::bitstream::UNZIGZAG;
use crate::error::{JpegError as E, ensure};
use crate::huffman::canonical_codes;
use crate::process::{
    AC_CHROMA_COUNTS, AC_CHROMA_VALUES, AC_LUMA_COUNTS, AC_LUMA_VALUES, DC_CHROMA_COUNTS,
    DC_LUMA_COUNTS, DC_VALUES,
};

const ICC_CHUNK_MAX: usize = 65533 - 14;
const LUMA_Q: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];
const CHROMA_Q: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

type CodeTable = [(u8, u16); 256];

const DC_CODES: [CodeTable; 2] = [
    code_table(&DC_LUMA_COUNTS, &DC_VALUES),
    code_table(&DC_CHROMA_COUNTS, &DC_VALUES),
];
const AC_CODES: [CodeTable; 2] = [
    code_table(&AC_LUMA_COUNTS, &AC_LUMA_VALUES),
    code_table(&AC_CHROMA_COUNTS, &AC_CHROMA_VALUES),
];

const fn code_table(counts: &[u8; 16], values: &[u8]) -> CodeTable {
    let (sizes, codes, _) = canonical_codes(counts);
    let (mut table, mut i) = ([(17_u8, 0_u16); 256], 0);
    while i < values.len() {
        table[values[i] as usize] = (sizes[i], codes[i] as u16);
        i += 1;
    }
    table
}

#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    acc: u64,
    bits: u32,
}

impl BitWriter {
    fn write_bits(&mut self, val: u32, size: u32) {
        if size == 0 {
            return;
        }
        assert!(size <= 32 && self.bits < 32);
        self.bits += size;
        self.acc |= u64::from(val) << (64 - self.bits);
        if self.bits >= 32 {
            let bytes = ((self.acc >> 32) as u32).to_be_bytes();
            if bytes.contains(&0xFF) {
                for b in bytes {
                    self.push_byte(b);
                }
            } else {
                self.bytes.extend_from_slice(&bytes);
            }
            (self.acc, self.bits) = (self.acc << 32, self.bits - 32);
        }
    }

    fn push_byte(&mut self, b: u8) {
        self.bytes.push(b);
        if b == 0xFF {
            self.bytes.push(0);
        }
    }

    fn symbol(&mut self, sym: u8, table: &CodeTable, bits: u16, bit_size: u8) {
        let (size, code) = table[usize::from(sym)];
        assert!(size <= 16);
        self.write_bits(
            (u32::from(code) << bit_size) | u32::from(bits),
            u32::from(size + bit_size),
        );
    }

    fn write_block(
        &mut self,
        blk: &[i32; 64],
        prev: i32,
        dc_t: &CodeTable,
        ac_t: &CodeTable,
    ) -> i32 {
        let (size, val) = encode_coeff(blk[0] - prev);
        self.symbol(size, dc_t, val, size);
        let (mut zz, mut nz, mut last) = ([0_i32; 64], 0_u64, 0_u32);
        for (pos, (dst, &idx)) in zz.iter_mut().zip(&UNZIGZAG).enumerate() {
            *dst = blk[idx];
            nz |= u64::from(pos > 0 && *dst != 0) << pos;
        }
        while nz != 0 {
            let pos = nz.trailing_zeros();
            let mut run = pos - last - 1;
            while run > 15 {
                self.symbol(0xF0, ac_t, 0, 0);
                run -= 16;
            }
            let (size, val) = encode_coeff(zz[pos as usize]);
            self.symbol(((run as u8) << 4) | size, ac_t, val, size);
            last = pos;
            nz &= nz - 1;
        }
        if last != 63 {
            self.symbol(0, ac_t, 0, 0);
        }
        blk[0]
    }

    fn segment(&mut self, marker: u8, fill: impl FnOnce(&mut Vec<u8>)) {
        self.bytes.extend_from_slice(&[0xFF, marker, 0, 0]);
        let start = self.bytes.len();
        fill(&mut self.bytes);
        let len = u16::try_from(self.bytes.len() - start + 2).expect("segment fits u16");
        self.bytes[start - 2..start].copy_from_slice(&len.to_be_bytes());
    }
}

fn encode_coeff(c: i32) -> (u8, u16) {
    let mag = c.unsigned_abs();
    assert!(mag <= u32::from(u16::MAX));
    let bits = (32 - mag.leading_zeros()) as u8;
    (
        bits,
        (if c < 0 { c - 1 } else { c } as u32 & ((1_u32 << bits) - 1)) as u16,
    )
}

pub fn encode(
    pixels: &[u8],
    width: u32,
    height: u32,
    color: Color,
    quality: u8,
    icc_profile: Option<&[u8]>,
) -> Result<Vec<u8>, E> {
    let expected = u64::from(width) * u64::from(height) * color.channels() as u64;
    if expected != pixels.len() as u64 {
        return Err(E::PixelLength {
            expected,
            actual: pixels.len(),
        });
    }
    ensure((1..=100).contains(&quality), E::Quality(quality))?;
    let profile = icc_profile.unwrap_or(&[]);
    ensure(
        profile.len() <= ICC_CHUNK_MAX * 255,
        E::IccProfileTooLarge(profile.len()),
    )?;
    let (Ok(fw), Ok(fh)) = (u16::try_from(width), u16::try_from(height)) else {
        return Err(E::Dimensions { width, height });
    };
    let q = u32::from(quality);
    let scale = if q < 50 { 5000 / q } else { 200 - q * 2 };
    let tables = [LUMA_Q, CHROMA_Q]
        .map(|t| t.map(|v| ((u32::from(v) * scale + 50) / 100).clamp(1, 255) as u8));
    let n = color.channels();
    let comps = &[(1_u8, 0_u8), (2, 1), (3, 1)][..n];
    let mut w = BitWriter::default();
    w.bytes.extend_from_slice(&[0xFF, 0xD8]);
    w.segment(0xE0, |b| {
        b.extend_from_slice(b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0")
    });
    let chunks = profile.chunks(ICC_CHUNK_MAX).len() as u8;
    for (i, chunk) in profile.chunks(ICC_CHUNK_MAX).enumerate() {
        w.segment(0xE2, |b| {
            b.extend_from_slice(b"ICC_PROFILE\0");
            b.extend_from_slice(&[i as u8 + 1, chunks]);
            b.extend_from_slice(chunk);
        });
    }
    w.segment(0xC0, |b| {
        b.extend_from_slice(&[
            8,
            (fh >> 8) as u8,
            fh as u8,
            (fw >> 8) as u8,
            fw as u8,
            n as u8,
        ]);
        for &(id, t) in comps {
            b.extend_from_slice(&[id, 0x11, t]);
        }
    });
    for (i, table) in tables[..n.min(2)].iter().enumerate() {
        w.segment(0xDB, |b| {
            b.push(i as u8);
            b.extend(UNZIGZAG.iter().map(|&p| table[p]));
        });
    }
    let dhts: [(u8, &[u8; 16], &[u8]); 4] = [
        (0x00, &DC_LUMA_COUNTS, &DC_VALUES),
        (0x10, &AC_LUMA_COUNTS, &AC_LUMA_VALUES),
        (0x01, &DC_CHROMA_COUNTS, &DC_VALUES),
        (0x11, &AC_CHROMA_COUNTS, &AC_CHROMA_VALUES),
    ];
    for &(hdr, counts, vals) in &dhts[..if n == 3 { 4 } else { 2 }] {
        w.segment(0xC4, |b| {
            b.push(hdr);
            b.extend_from_slice(counts);
            b.extend_from_slice(vals);
        });
    }
    w.segment(0xDA, |b| {
        b.push(n as u8);
        for &(id, t) in comps {
            b.extend_from_slice(&[id, (t << 4) | t]);
        }
        b.extend_from_slice(&[0, 63, 0]);
    });
    let (width, height) = (width as usize, height as usize);
    let (mut coeffs, mut prev) = ([0_i32; 64], [0_i32; 3]);
    let (mut rows, mut planes) = ([[0_u8; 24]; 8], [[0_u8; 64]; 3]);
    for y in (0..height).step_by(8) {
        for x in (0..width).step_by(8) {
            if color == Color::Luma {
                for (r, row) in planes[0].as_chunks_mut::<8>().0.iter_mut().enumerate() {
                    gather_row::<1>(pixels, width, height, x, y + r, row);
                }
            } else {
                for (r, row) in rows.iter_mut().enumerate() {
                    gather_row::<3>(pixels, width, height, x, y + r, row);
                }
                convert_rows(&rows, &mut planes);
            }
            for c in 0..n {
                let t = usize::from(c > 0);
                transform(&planes[c], &mut coeffs, &tables[t]);
                prev[c] = w.write_block(&coeffs, prev[c], &DC_CODES[t], &AC_CODES[t]);
            }
        }
    }
    w.write_bits(0x7F, 7);
    while w.bits >= 8 {
        w.push_byte((w.acc >> 56) as u8);
        (w.acc, w.bits) = (w.acc << 8, w.bits - 8);
    }
    w.bytes.extend_from_slice(&[0xFF, 0xD9]);
    Ok(w.bytes)
}

fn gather_row<const N: usize>(px: &[u8], w: usize, h: usize, x: usize, y: usize, dst: &mut [u8]) {
    let row = y.min(h - 1) * w;
    if x + 8 <= w {
        dst.copy_from_slice(&px[(row + x) * N..(row + x + 8) * N]);
    } else {
        for (col, out) in dst.as_chunks_mut::<N>().0.iter_mut().enumerate() {
            let s = (row + (x + col).min(w - 1)) * N;
            out.copy_from_slice(&px[s..s + N]);
        }
    }
}

fn convert_rows(rows: &[[u8; 24]; 8], planes: &mut [[u8; 64]; 3]) {
    if nanocode_sys::jpeg::rgb_to_ycbcr(rows, planes) {
        return;
    }
    let cr = (128 << 16) + ((1 << 15) - 1);
    for (row, pixels) in rows.iter().enumerate() {
        for (col, p) in pixels.as_chunks::<3>().0.iter().enumerate() {
            let (r, g, b) = (i32::from(p[0]), i32::from(p[1]), i32::from(p[2]));
            let i = row * 8 + col;
            planes[0][i] = ((19595 * r + 38469 * g + 7471 * b + ((1 << 15) - 1)) >> 16) as u8;
            planes[1][i] = ((-11059 * r - 21709 * g + 32768 * b + cr) >> 16) as u8;
            planes[2][i] = ((32768 * r - 27439 * g - 5329 * b + cr) >> 16) as u8;
        }
    }
}

fn transform(samples: &[u8; 64], coeffs: &mut [i32; 64], table: &[u8; 64]) {
    if nanocode_sys::jpeg::forward_dct_quantize(samples, table, coeffs) {
        return;
    }
    for y in 0..8 {
        let out = dct_1d(
            core::array::from_fn(|i| i32::from(samples[y * 8 + i])),
            true,
        );
        coeffs[y * 8..y * 8 + 8].copy_from_slice(&out);
    }
    for x in 0..8 {
        for (r, v) in dct_1d(core::array::from_fn(|r| coeffs[x + 8 * r]), false)
            .into_iter()
            .enumerate()
        {
            coeffs[x + 8 * r] = v;
        }
    }
    for (c, &f) in coeffs.iter_mut().zip(table) {
        let v = (*c / 8) as f32 / f32::from(f);
        let w = v as i32;
        let frac = v - w as f32;
        *c = if frac >= 0.5 {
            w + 1
        } else if frac <= -0.5 {
            w - 1
        } else {
            w
        };
    }
}

const fn dct_1d(v: [i32; 8], row_pass: bool) -> [i32; 8] {
    let (t0, t1, t2, t3) = (v[0] + v[7], v[1] + v[6], v[2] + v[5], v[3] + v[4]);
    let (t10, t12, t11, t13) = (t0 + t3, t0 - t3, t1 + t2, t1 - t2);
    let (e0, e4, z_round, shift) = if row_pass {
        ((t10 + t11 - 1024) << 2, (t10 - t11) << 2, 1 << 10, 11)
    } else {
        ((t10 + 2 + t11) >> 2, (t10 + 2 - t11) >> 2, 1 << 14, 15)
    };
    let z1 = (t12 + t13) * 4433 + z_round;
    let (d0, d1, d2, d3) = (v[0] - v[7], v[1] - v[6], v[2] - v[5], v[3] - v[4]);
    let (o12, o13) = (d0 + d2, d1 + d3);
    let oz = (o12 + o13) * 9633 + (1 << 10);
    let (o12, o13) = (o12 * -3196 + oz, o13 * -16_069 + oz);
    let (z03, z12) = ((d0 + d3) * -7373, (d1 + d2) * -20_995);
    [
        e0,
        (d0 * 12_299 + z03 + o12) >> shift,
        (z1 + t12 * 6270) >> shift,
        (d1 * 25_172 + z12 + o13) >> shift,
        e4,
        (d2 * 16_819 + z12 + o12) >> shift,
        (z1 - t13 * 15_137) >> shift,
        (d3 * 2446 + z03 + o13) >> shift,
    ]
}
