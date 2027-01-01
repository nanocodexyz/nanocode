use alloc::vec;
use alloc::vec::Vec;

pub(crate) enum Transform {
    Predictor { size_bits: u8, data: Vec<u8> },
    Color { size_bits: u8, data: Vec<u8> },
    SubtractGreen,
    ColorIndexing { table_size: u16, table: Vec<u8> },
}

pub(crate) const fn subsample(size: usize, bits: u8) -> usize {
    (size + (1 << bits) - 1) >> bits
}

#[inline(always)]
const fn add_px(a: u32, b: u32) -> u32 {
    ((a & 0x7f7f_7f7f) + (b & 0x7f7f_7f7f)) ^ ((a ^ b) & 0x8080_8080)
}

#[inline(always)]
const fn avg_px(a: u32, b: u32) -> u32 {
    (a & b) + (((a ^ b) & 0xfefe_fefe) >> 1)
}

const fn color_delta(t: u8, c: u8) -> u8 {
    ((t as i8 as i16 * c as i8 as i16) >> 5) as u8
}

impl Transform {
    pub(crate) fn apply(&self, out: &mut [u8], width: &mut u16, full_w: u16, height: u16) {
        let len = usize::from(*width) * usize::from(height) * 4;
        match self {
            Self::Predictor { size_bits, data } => {
                apply_predictor(
                    &mut out[..len],
                    usize::from(*width),
                    usize::from(height),
                    *size_bits,
                    data,
                );
            }
            Self::Color { size_bits, data } => {
                let w = usize::from(*width);
                let bw = subsample(w, *size_bits);
                for (y, row) in out[..len].chunks_exact_mut(w * 4).enumerate() {
                    let rd = &data[(y >> size_bits) * bw * 4..];
                    for (blk, t) in row.chunks_mut(4 << size_bits).zip(rd.as_chunks::<4>().0) {
                        for px in blk.as_chunks_mut::<4>().0 {
                            let g = px[1];
                            let r = px[0].wrapping_add(color_delta(t[2], g));
                            px[0] = r;
                            px[2] = px[2]
                                .wrapping_add(color_delta(t[1], g))
                                .wrapping_add(color_delta(t[0], r));
                        }
                    }
                }
            }
            Self::SubtractGreen => {
                for px in out[..len].as_chunks_mut::<4>().0 {
                    px[0] = px[0].wrapping_add(px[1]);
                    px[2] = px[2].wrapping_add(px[1]);
                }
            }
            Self::ColorIndexing { table_size, table } => {
                *width = full_w;
                apply_color_indexing(
                    out,
                    usize::from(full_w),
                    usize::from(height),
                    *table_size,
                    table,
                );
            }
        }
    }
}

fn apply_predictor(img: &mut [u8], w: usize, h: usize, bits: u8, preds: &[u8]) {
    let (bw, rb) = (subsample(w, bits), w * 4);
    img[3] = img[3].wrapping_add(0xff);
    for i in 4..rb {
        img[i] = img[i].wrapping_add(img[i - 4]);
    }
    for y in 1..h {
        for c in 0..4 {
            img[y * rb + c] = img[y * rb + c].wrapping_add(img[(y - 1) * rb + c]);
        }
        for bx in 0..bw {
            let mode = preds[((y >> bits) * bw + bx) * 4 + 1];
            let s = (y * w + (bx << bits).max(1)) * 4;
            let e = (y * w + ((bx + 1) << bits).min(w)) * 4;
            predict_range(img, s, e, rb, mode);
        }
    }
}

fn predict_range(img: &mut [u8], start: usize, end: usize, rb: usize, mode: u8) {
    let (prev, cur) = img[..end].split_at_mut(start);
    let above = &prev[start - rb - 4..end - rb + 4];
    let (tl, top, tr) = (
        &above[..cur.len()],
        &above[4..][..cur.len()],
        &above[8..][..cur.len()],
    );
    let mut left = u32::from_le_bytes(prev[start - 4..].try_into().unwrap());
    match mode {
        0 => {
            for px in cur.as_chunks_mut::<4>().0 {
                px[3] = px[3].wrapping_add(0xff);
            }
        }
        2..=4 => {
            let src = [top, tr, tl][usize::from(mode - 2)];
            for (v, &n) in cur.iter_mut().zip(src) {
                *v = v.wrapping_add(n);
            }
        }
        8 | 9 => {
            let (a, b) = if mode == 8 { (tl, top) } else { (top, tr) };
            for ((v, &x), &y) in cur.iter_mut().zip(a).zip(b) {
                *v = v.wrapping_add(((x as u16 + y as u16) >> 1) as u8);
            }
        }
        1..=13 => {
            for (px, n) in cur
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(above.as_chunks::<4>().0.windows(3))
            {
                let (tl, t, tr) = (
                    u32::from_le_bytes(n[0]),
                    u32::from_le_bytes(n[1]),
                    u32::from_le_bytes(n[2]),
                );
                let p = match mode {
                    1 => left,
                    5 => avg_px(avg_px(left, tr), t),
                    6 => avg_px(left, tl),
                    7 => avg_px(left, t),
                    10 => avg_px(avg_px(left, tl), avg_px(t, tr)),
                    11 => {
                        let (lc, tlc, tc) = (left.to_le_bytes(), tl.to_le_bytes(), t.to_le_bytes());
                        let dl: u16 = (0..4).map(|c| u16::from(tc[c].abs_diff(tlc[c]))).sum();
                        let dt: u16 = (0..4).map(|c| u16::from(lc[c].abs_diff(tlc[c]))).sum();
                        if dl < dt { left } else { t }
                    }
                    12 => {
                        let (lc, tlc, tc) = (left.to_le_bytes(), tl.to_le_bytes(), t.to_le_bytes());
                        u32::from_le_bytes(core::array::from_fn(|c| {
                            (i16::from(lc[c]) + i16::from(tc[c]) - i16::from(tlc[c])).clamp(0, 255)
                                as u8
                        }))
                    }
                    _ => {
                        let (ac, tlc) = (avg_px(left, t).to_le_bytes(), tl.to_le_bytes());
                        u32::from_le_bytes(core::array::from_fn(|c| {
                            let a = i16::from(ac[c]);
                            (a + (a - i16::from(tlc[c])) / 2).clamp(0, 255) as u8
                        }))
                    }
                };
                left = add_px(u32::from_le_bytes(*px), p);
                *px = left.to_le_bytes();
            }
        }
        _ => {}
    }
}

fn apply_color_indexing(img: &mut [u8], w: usize, h: usize, table_size: u16, table: &[u8]) {
    let mut palette = [[0u8; 4]; 256];
    for (dst, src) in palette.iter_mut().zip(table.as_chunks::<4>().0) {
        *dst = *src;
    }
    if table_size > 16 {
        for px in img[..w * h * 4].as_chunks_mut::<4>().0 {
            *px = palette[usize::from(px[1])];
        }
        return;
    }
    let wbits: u8 = match table_size {
        0..=2 => 3,
        3..=4 => 2,
        _ => 1,
    };
    let (bpe, pw) = (8 >> wbits, subsample(w, wbits));
    let (mask, ppb_mask) = ((1u8 << bpe) - 1, (1usize << wbits) - 1);
    let mut packed = vec![0u8; pw];
    for y in (0..h).rev() {
        for (v, px) in packed
            .iter_mut()
            .zip(img[y * pw * 4..][..pw * 4].as_chunks::<4>().0)
        {
            *v = px[1];
        }
        for (x, px) in img[y * w * 4..][..w * 4]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .enumerate()
        {
            *px = palette[usize::from((packed[x >> wbits] >> ((x & ppb_mask) as u8 * bpe)) & mask)];
        }
    }
}
